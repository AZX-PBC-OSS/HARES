//! Multi-head mini-split runtime wiring: the composite in the live dwelling
//! stepping pipeline, per-zone telemetry and metrics, dual end-use recording,
//! the natural-ventilation interlock, per-zone thermal consistency checks,
//! checkpoint resume, and end-to-end assembly and conservation verification.

mod common;

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array, Float64Array};
use arrow::record_batch::RecordBatch;
use common::{assert_step_bitwise, cz2a_config, project_root};
use hares_core::{Dwelling, DwellingBlueprintBuilder, DwellingConfig, RunResult, StepResult};
use hares_input::{Destination, Frequency, InputSource, ReportSpec, Selection};
use hares_types::{ControlSignal, EndUse, HaresError, OperatingMode, ZoneId, telemetry_keys as tk};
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
    multi_head_config_at(xml, manifest, steps, report_verbosity, STEP_SECS)
}

fn multi_head_config_at(
    xml: &str,
    manifest: &str,
    steps: usize,
    report_verbosity: u8,
    step_secs: i64,
) -> DwellingConfig {
    let mut config = cz2a_config(((steps as i64) * step_secs).max(step_secs), step_secs, None);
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

fn composite_equipment(dwelling: &Dwelling) -> &dyn hares_equipment::Equipment {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type.as_ref() == "Multi Head Mini Split")
        .map(|eq| eq.as_ref())
        .expect("the multi-head composite is on the roster")
}

fn composite_zones(dwelling: &Dwelling) -> Vec<ZoneId> {
    let hares_equipment::EquipmentZoneBindings::Many(zones) =
        composite_equipment(dwelling).zone_bindings()
    else {
        panic!("the composite binds multiple head zones");
    };
    zones.to_vec()
}

fn assert_composite_state_bitwise(left: &Dwelling, right: &Dwelling, label: &str) {
    let left_eq = composite_equipment(left);
    let right_eq = composite_equipment(right);
    for (key, value) in left_eq.telemetry().iter_all() {
        let other = right_eq.telemetry().get(key).unwrap_or_else(|| {
            panic!("{label}: telemetry key '{key}' missing on the restored composite")
        });
        assert_eq!(
            value.to_bits(),
            other.to_bits(),
            "{label}: composite telemetry '{key}' differs on bits"
        );
    }
    assert_eq!(
        postcard::to_allocvec(left_eq.core_output()).expect("left core output serializes"),
        postcard::to_allocvec(right_eq.core_output()).expect("right core output serializes"),
        "{label}: composite core outputs differ on bits"
    );
    for zone in composite_zones(left) {
        assert_eq!(
            left_eq.per_zone_thermal_output_w(zone).map(f64::to_bits),
            right_eq.per_zone_thermal_output_w(zone).map(f64::to_bits),
            "{label}: per-zone thermal output for zone {} differs",
            zone.0
        );
        assert_eq!(
            left_eq.per_zone_hvac_electric_w(zone).map(f64::to_bits),
            right_eq.per_zone_hvac_electric_w(zone).map(f64::to_bits),
            "{label}: per-zone electric attribution for zone {} differs",
            zone.0
        );
        assert_eq!(
            left_eq
                .per_zone_unmet_sensible_w(zone)
                .map(|(heating, cooling)| (heating.to_bits(), cooling.to_bits())),
            right_eq
                .per_zone_unmet_sensible_w(zone)
                .map(|(heating, cooling)| (heating.to_bits(), cooling.to_bits())),
            "{label}: per-zone unmet demand for zone {} differs on bits",
            zone.0
        );
    }
}

fn assert_first_post_restore_ideal_capacities_match(
    continuous: &Dwelling,
    restored: &Dwelling,
    label: &str,
) {
    let expected = continuous
        .thermal_solver()
        .snapshot_state()
        .last_good_capacity_w;
    let actual = restored
        .thermal_solver()
        .snapshot_state()
        .last_good_capacity_w;
    assert!(
        !expected.is_empty(),
        "{label}: the first post-restore step must solve ideal capacity"
    );
    assert_eq!(
        actual.len(),
        expected.len(),
        "{label}: first post-restore ideal-capacity zone count differs"
    );
    for ((actual_zone, actual_capacity), (expected_zone, expected_capacity)) in
        actual.iter().zip(&expected)
    {
        assert_eq!(
            actual_zone, expected_zone,
            "{label}: first post-restore ideal-capacity zone differs"
        );
        assert_eq!(
            actual_capacity.to_bits(),
            expected_capacity.to_bits(),
            "{label}: first post-restore ideal capacity for zone {actual_zone:?} differs on bits"
        );
    }
}

fn assert_runs_match_bitwise(
    continuous: &mut Dwelling,
    restored: &mut Dwelling,
    remaining_steps: usize,
    label: &str,
) {
    for step in 0..remaining_steps {
        let expected = continuous
            .step()
            .unwrap_or_else(|err| panic!("{label}: continuous step {step} fails: {err}"));
        let actual = restored
            .step()
            .unwrap_or_else(|err| panic!("{label}: restored step {step} fails: {err}"));
        assert_step_bitwise(
            &actual,
            &expected,
            &format!("{label}: post-restore step {step}"),
        );
        assert_composite_state_bitwise(restored, continuous, &format!("{label}: step {step}"));
    }
}

fn assert_reports_and_metrics_match(
    continuous: &mut Dwelling,
    restored: &mut Dwelling,
    label: &str,
) {
    let expected = continuous.finish().expect("continuous run finishes");
    let actual = restored.finish().expect("restored run finishes");
    assert_eq!(
        actual.reports.len(),
        expected.reports.len(),
        "{label}: report count differs"
    );
    for (actual_report, expected_report) in actual.reports.iter().zip(&expected.reports) {
        assert_eq!(
            actual_report.name, expected_report.name,
            "{label}: report name"
        );
        assert_eq!(
            actual_report.rows, expected_report.rows,
            "{label}: row count"
        );
        assert_eq!(
            actual_report.batches(),
            expected_report.batches(),
            "{label}: report '{}' frames differ",
            actual_report.name
        );
        let actual_columns = batch_f64_columns(actual_report.batches());
        let expected_columns = batch_f64_columns(expected_report.batches());
        assert_eq!(
            actual_columns.len(),
            expected_columns.len(),
            "{label}: report '{}' float-column count differs",
            actual_report.name
        );
        for (name, actual_values) in actual_columns {
            let expected_values = expected_columns.get(&name).unwrap_or_else(|| {
                panic!(
                    "{label}: report '{}' is missing float column '{name}'",
                    actual_report.name
                )
            });
            assert_eq!(
                actual_values.len(),
                expected_values.len(),
                "{label}: report '{name}' row count differs"
            );
            for (row, (actual, expected)) in actual_values.iter().zip(expected_values).enumerate() {
                assert_eq!(
                    actual.map(f64::to_bits),
                    expected.map(f64::to_bits),
                    "{label}: report column '{name}' row {row} differs on bits"
                );
            }
        }
    }
    let actual_metrics = actual.metrics.as_ref().expect("restored metrics present");
    let expected_metrics = expected
        .metrics
        .as_ref()
        .expect("continuous metrics present");
    let actual_metrics_json =
        serde_json::to_value(actual_metrics).expect("restored metrics serialize");
    let expected_metrics_json =
        serde_json::to_value(expected_metrics).expect("continuous metrics serialize");
    assert_eq!(
        serde_json::to_vec(&actual_metrics_json).expect("restored metrics canonicalize"),
        serde_json::to_vec(&expected_metrics_json).expect("continuous metrics canonicalize"),
        "{label}: per-zone metrics differ on bits"
    );
    for key in ["living", "bedroom"] {
        let zone = actual_metrics
            .zone_metrics
            .get(key)
            .unwrap_or_else(|| panic!("{label}: zone metrics for '{key}'"));
        assert!(
            zone.hvac_electric_kwh.is_some()
                && zone.hvac_heating_delivered_kwh.is_some()
                && zone.hvac_cooling_delivered_kwh.is_some()
                && zone.unmet_heating_kwh.is_some()
                && zone.unmet_cooling_kwh.is_some(),
            "{label}: multi-head zone metrics for '{key}' are populated"
        );
    }
}

#[test]
fn multi_head_checkpoint_restore_mid_defrost_is_bitwise_continuous() {
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let steps = 12;
    let config = multi_head_config_at(&xml, &manifest, steps, 8, 60);
    let mut continuous = Dwelling::from_config(config.clone()).expect("continuous builds");
    let mut checkpoint_step = None;
    for step in 0..6 {
        let result = continuous.step().expect("defrost warm-in step runs");
        let telemetry = composite_equipment(&continuous).telemetry();
        let defrost_active = telemetry.get(tk::DEFROST_ACTIVE).unwrap_or(0.0) > 0.5;
        if defrost_active && result.hvac_heating_w > 1.0 {
            checkpoint_step = Some(step);
            break;
        }
    }
    let checkpoint_step =
        checkpoint_step.expect("the cold heating run reaches an active defrost step");
    let checkpoint = continuous
        .save_checkpoint()
        .expect("mid-defrost checkpoint saves");
    let mut restored = Dwelling::from_config(config).expect("restored target builds");
    restored
        .load_checkpoint(checkpoint)
        .expect("mid-defrost checkpoint restores");

    let expected_first = continuous
        .step()
        .expect("continuous first post-restore step");
    let actual_first = restored.step().expect("restored first post-restore step");
    assert_step_bitwise(
        &actual_first,
        &expected_first,
        &format!("mid-defrost first post-restore step after checkpoint step {checkpoint_step}"),
    );
    assert_composite_state_bitwise(
        &restored,
        &continuous,
        "mid-defrost first post-restore step",
    );
    assert_first_post_restore_ideal_capacities_match(&continuous, &restored, "mid-defrost");
    let delivered_keys: Vec<String> = composite_equipment(&restored)
        .telemetry()
        .keys()
        .filter(|key| key.ends_with("_delivered_coil_w"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        delivered_keys.len(),
        2,
        "both heads publish coil delivery telemetry"
    );
    for key in delivered_keys {
        let delivered = composite_equipment(&restored)
            .telemetry()
            .get(&key)
            .unwrap_or_else(|| panic!("missing coil delivery telemetry '{key}'"));
        assert!(
            delivered > 0.0,
            "the first post-restore defrost step drives ideal capacity ({key} = {delivered} W)"
        );
    }
    assert_runs_match_bitwise(
        &mut continuous,
        &mut restored,
        steps - checkpoint_step - 2,
        "mid-defrost",
    );
    assert_reports_and_metrics_match(&mut continuous, &mut restored, "mid-defrost");
}

#[test]
fn multi_head_checkpoint_restore_mid_reversal_lock_is_bitwise_continuous() {
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let steps = 16;
    let config = multi_head_config_at(&xml, &manifest, steps, 8, 60);
    let mut continuous = Dwelling::from_config(config.clone()).expect("continuous builds");
    let mut heated = false;
    for _ in 0..6 {
        let result = continuous.step().expect("heating warm-in step runs");
        if result.hvac_heating_w > 1.0 {
            heated = true;
            break;
        }
    }
    assert!(
        heated,
        "the cold fixture must deliver heating before the reversal"
    );
    let living = zone_id(&continuous, "living");
    let bedroom = zone_id(&continuous, "bedroom");
    for zone in [living, bedroom] {
        continuous.apply_control(
            "Multi Head Mini Split",
            ControlSignal::ZoneThermalSetpoint {
                zone,
                heating_setpoint_c: Some(10.0),
                cooling_setpoint_c: Some(15.5),
                deadband_c: None,
            },
        );
    }
    let held = continuous
        .step()
        .expect("the reversal-locked step succeeds");
    assert_eq!(
        held.hvac_cooling_w, 0.0,
        "the 300 s reversal lock holds the opposite mode off mid-lock"
    );
    let checkpoint = continuous
        .save_checkpoint()
        .expect("mid-reversal checkpoint saves");
    let mut restored = Dwelling::from_config(config).expect("restored target builds");
    restored
        .load_checkpoint(checkpoint)
        .expect("mid-reversal checkpoint restores");

    let mut cooling_committed = false;
    for step in 0..6 {
        let expected = continuous.step().expect("continuous post-restore step");
        let actual = restored.step().expect("restored post-restore step");
        assert_step_bitwise(
            &actual,
            &expected,
            &format!("mid-reversal post-restore step {step}"),
        );
        assert_composite_state_bitwise(
            &restored,
            &continuous,
            &format!("mid-reversal step {step}"),
        );
        if step == 0 {
            assert_eq!(
                actual.hvac_cooling_w, 0.0,
                "the first post-restore step remains inside the reversal lock"
            );
            assert_first_post_restore_ideal_capacities_match(
                &continuous,
                &restored,
                "mid-reversal",
            );
        }
        cooling_committed |= actual.hvac_cooling_w > 1.0;
    }
    assert!(
        cooling_committed,
        "the reversal lock expires and cooling begins within the post-restore window"
    );
    assert_reports_and_metrics_match(&mut continuous, &mut restored, "mid-reversal");
}

#[test]
fn multi_head_checkpoint_rejects_mismatched_blob_version_and_malformed_zone_metrics() {
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let config = multi_head_config_at(&xml, &manifest, 4, 8, 60);
    let mut source = Dwelling::from_config(config.clone()).expect("source builds");
    source.step().expect("source warm-in step");
    source.step().expect("source step");
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");

    let mut target = Dwelling::from_config(config.clone()).expect("target builds");
    target.step().expect("target step");
    let before = target
        .save_checkpoint()
        .expect("target pre-restore checkpoint");

    let mut wrong_version = checkpoint.clone();
    let blob = wrong_version
        .equipment_states
        .iter_mut()
        .find(|state| state.name == "Multi Head Mini Split")
        .expect("the composite blob rides the checkpoint")
        .blob
        .as_mut_slice();
    blob[..4].copy_from_slice(&2u32.to_le_bytes());
    let err = target
        .load_checkpoint(wrong_version)
        .expect_err("a mismatched equipment-local blob version fails closed");
    let message = err.to_string();
    assert!(
        message.contains("Multi Head Mini Split checkpoint version mismatch")
            && message.contains("blob=2")
            && message.contains("expected=1"),
        "got: {message}"
    );
    assert!(
        matches!(err, HaresError::Equipment(_)),
        "equipment blob version mismatch is a typed Equipment error, got {err:?}"
    );
    assert_eq!(
        target
            .save_checkpoint()
            .expect("target checkpoint after refusal"),
        before,
        "the rejected blob version leaves the dwelling unchanged"
    );

    let mut malformed = checkpoint.clone();
    let zone_accumulators = &mut malformed
        .metrics
        .as_mut()
        .expect("the metrics snapshot rides the checkpoint")
        .accumulators
        .zone_accumulators;
    assert!(
        !zone_accumulators.is_empty(),
        "a multi-head metrics run carries per-zone accumulators"
    );
    zone_accumulators[0].hvac_electric_j = -1.0;
    let err = target
        .load_checkpoint(malformed)
        .expect_err("a negative zone electric accumulator fails closed");
    let message = err.to_string();
    assert!(
        message.contains("zone_accumulators[0].hvac_electric_j is negative"),
        "got: {message}"
    );
    assert!(
        matches!(err, HaresError::InvalidState(_)),
        "malformed metrics accumulator is a typed InvalidState error, got {err:?}"
    );
    assert_eq!(
        target
            .save_checkpoint()
            .expect("target checkpoint after refusal"),
        before,
        "the rejected zone accumulator leaves the dwelling unchanged"
    );

    let mut malformed = checkpoint.clone();
    malformed
        .metrics
        .as_mut()
        .expect("the metrics snapshot rides the checkpoint")
        .accumulators
        .zone_accumulators[0]
        .unmet_heating_j = f64::NAN;
    let err = target
        .load_checkpoint(malformed)
        .expect_err("a non-finite zone unmet accumulator fails closed");
    let message = err.to_string();
    assert!(
        message.contains("zone_accumulators[0].unmet_heating_j is not finite"),
        "got: {message}"
    );
    assert_eq!(
        target
            .save_checkpoint()
            .expect("target checkpoint after refusal"),
        before,
        "the rejected non-finite zone accumulator leaves the dwelling unchanged"
    );
}

fn xml_without_heat_pump() -> String {
    let xml = fixture_xml();
    let start = xml.find("<HeatPump>").expect("heat pump opens");
    let end = xml.find("</HeatPump>").expect("heat pump closes") + "</HeatPump>".len();
    format!("{}{}", &xml[..start], &xml[end..])
}

fn reverse_indoor_head_order(xml: &str) -> String {
    let first_start = xml.find("<IndoorHead>").expect("first IndoorHead opens");
    let first_end = xml[first_start..]
        .find("</IndoorHead>")
        .expect("first IndoorHead closes")
        + first_start
        + "</IndoorHead>".len();
    let second_start = xml[first_end..]
        .find("<IndoorHead>")
        .expect("second IndoorHead opens")
        + first_end;
    let second_end = xml[second_start..]
        .find("</IndoorHead>")
        .expect("second IndoorHead closes")
        + second_start
        + "</IndoorHead>".len();
    let first = &xml[first_start..first_end];
    let second = &xml[second_start..second_end];
    let separator = &xml[first_end..second_start];
    format!(
        "{}{}{}{}{}",
        &xml[..first_start],
        second,
        separator,
        first,
        &xml[second_end..]
    )
}

fn manifest_mini_split(equipment: &str, reverse_heads: bool) -> String {
    let living_head = r#"[[mini_split_systems.heads]]
head_id = "h_liv"
zone_key = "living"
cooling_capacity_w = 3500.0
heating_capacity_w = 3600.0
rated_shr = 0.8
fan_power_w = 30.0
"#;
    let bedroom_head = r#"[[mini_split_systems.heads]]
head_id = "h_bed"
zone_key = "bedroom"
cooling_capacity_w = 2500.0
heating_capacity_w = 2600.0
rated_shr = 0.8
fan_power_w = 25.0
"#;
    let heads = if reverse_heads {
        format!("{bedroom_head}\n{living_head}")
    } else {
        format!("{living_head}\n{bedroom_head}")
    };
    format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 40.0
volume_m3 = 100.0
heating_setpoint_c = 30.0
cooling_setpoint_c = 35.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 30.0
volume_m3 = 75.0
heating_setpoint_c = 30.0
cooling_setpoint_c = 35.0

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "bedroom"
share = 0.4

[[mini_split_systems]]
equipment = "{equipment}"
[mini_split_systems.outdoor]
pan_heater_w = 120.0
[mini_split_systems.outdoor.cooling]
rating = {{ kind = "SEER2", value = 18.0 }}
rated_capacity_w = 8000.0
[mini_split_systems.outdoor.heating]
rating = {{ kind = "HSPF2", value = 9.0 }}
rated_capacity_w = 8000.0

{heads}"#
    )
}

fn assert_multi_head_step_conservation(dwelling: &Dwelling, result: &StepResult, label: &str) {
    let composite = composite_equipment(dwelling);
    let core = composite.core_output();
    let meter = core
        .flows
        .electric_w
        .expect("the composite publishes its meter")
        .net_consumption_w();
    let zones = composite_zones(dwelling);
    let sum_electric: f64 = zones
        .iter()
        .map(|zone| {
            composite
                .per_zone_hvac_electric_w(*zone)
                .unwrap_or_else(|| panic!("{label}: zone {} has no electric attribution", zone.0))
        })
        .sum();
    assert!(
        (sum_electric - meter).abs() <= 1e-12,
        "{label}: per-head electric sum {sum_electric} W must close on meter {meter} W within 1e-12 W"
    );
    let heating_channel = composite.electric_power_for_end_use(&EndUse::HVAC_HEATING);
    let cooling_channel = composite.electric_power_for_end_use(&EndUse::HVAC_COOLING);
    assert!(
        (heating_channel + cooling_channel - meter).abs() <= 1e-12,
        "{label}: dual end-use channels {} + {} W must close on the meter {meter} W",
        heating_channel,
        cooling_channel
    );
    assert_eq!(
        (heating_channel + cooling_channel).to_bits(),
        meter.to_bits(),
        "{label}: dual end-use channel sum must carry the identical meter bits"
    );
    assert_eq!(
        result.net_electric_power_w.to_bits(),
        meter.to_bits(),
        "{label}: the dwelling's electrical port total must carry the identical composite meter bits"
    );
    let core_thermal = core
        .flows
        .thermal_output_w
        .expect("the composite publishes its thermal output");
    let per_zone_thermal: f64 = zones
        .iter()
        .map(|zone| {
            composite
                .per_zone_thermal_output_w(*zone)
                .unwrap_or_else(|| panic!("{label}: zone {} has no thermal delivery", zone.0))
        })
        .sum();
    assert!(
        (per_zone_thermal - core_thermal).abs() <= 1e-12,
        "{label}: per-zone thermal sum {per_zone_thermal} W must equal core output {core_thermal} W"
    );
    let gains = dwelling.thermal_solver().component_gains();
    for zone in &zones {
        let zone_gains = gains
            .by_zone
            .iter()
            .find(|(candidate, _)| candidate == zone)
            .map(|(_, gains)| gains)
            .unwrap_or_else(|| panic!("{label}: zone {} gains are published", zone.0));
        let signed_gain = zone_gains.hvac_heating_w + zone_gains.hvac_cooling_w;
        let delivered = composite
            .per_zone_thermal_output_w(*zone)
            .expect("zone thermal output");
        // Production's per-zone consistency check validates the full HVAC
        // port delta against per_zone_thermal_output_w every step. The
        // envelope component-gain column carries the zone sensible column
        // without the humidity-port latent share, so compare it directly on
        // heating steps where latent delivery is zero.
        if delivered >= 0.0 {
            assert!(
                (signed_gain - delivered).abs() <= 1e-12,
                "{label}: zone {} thermal consistency: gains {signed_gain} W vs composite {delivered} W",
                zone.0
            );
        }
        let (unmet_heating, unmet_cooling) = composite
            .per_zone_unmet_sensible_w(*zone)
            .expect("zone unmet demand");
        assert!(unmet_heating.is_finite() && unmet_heating >= 0.0);
        assert!(unmet_cooling.is_finite() && unmet_cooling >= 0.0);
    }
    assert_eq!(
        dwelling.health().port_rollbacks,
        0,
        "{label}: a consistent multi-head step must not roll back"
    );
}

fn assert_checkpoint_bitwise(
    left: &hares_core::DwellingCheckpoint,
    right: &hares_core::DwellingCheckpoint,
    label: &str,
) {
    // JSON `Value`'s ordered maps remove iteration noise while preserving
    // numeric distinctions such as signed zero.
    let left = serde_json::to_value(left).expect("left checkpoint serializes");
    let right = serde_json::to_value(right).expect("right checkpoint serializes");
    assert_eq!(
        serde_json::to_vec(&left).expect("left canonical checkpoint serializes"),
        serde_json::to_vec(&right).expect("right canonical checkpoint serializes"),
        "{label}: end-of-run checkpoint state must be bitwise identical"
    );
}

fn run_multi_head_pair(left: &mut Dwelling, right: &mut Dwelling, steps: usize, label: &str) {
    for step in 0..steps {
        let expected = left
            .step()
            .unwrap_or_else(|err| panic!("{label}: left step {step} fails: {err}"));
        let actual = right
            .step()
            .unwrap_or_else(|err| panic!("{label}: right step {step} fails: {err}"));
        assert_multi_head_step_conservation(left, &expected, &format!("{label}: left step {step}"));
        assert_multi_head_step_conservation(right, &actual, &format!("{label}: right step {step}"));
        assert_step_bitwise(&actual, &expected, &format!("{label}: step {step}"));
        assert_composite_state_bitwise(right, left, &format!("{label}: step {step}"));
    }
    let right_checkpoint = right.save_checkpoint().expect("right checkpoint");
    let left_checkpoint = left.save_checkpoint().expect("left checkpoint");
    assert_checkpoint_bitwise(&left_checkpoint, &right_checkpoint, label);
    assert_reports_and_metrics_match(left, right, label);
}

#[test]
fn multi_head_hpxml_declaration_order_permutation_is_bit_identical_end_to_end() {
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = fixture_xml_with_setpoints(86.0, 95.0, 86.0, 95.0);
    let reversed_xml = reverse_indoor_head_order(&xml);
    assert_ne!(xml, reversed_xml, "the head declaration order is reversed");
    let steps = 24;
    let mut forward = Dwelling::from_config(multi_head_config(&xml, &manifest, steps, 8))
        .expect("forward-declared dwelling builds");
    let mut reversed = Dwelling::from_config(multi_head_config(&reversed_xml, &manifest, steps, 8))
        .expect("reversed-declared dwelling builds");
    assert_eq!(
        forward.equipment().len(),
        1,
        "the HPXML fixture carries the composite alone"
    );
    run_multi_head_pair(&mut forward, &mut reversed, steps, "hpxml head permutation");
}

#[test]
fn multi_head_cooling_assembly_conserves_energy_ports_and_meters() {
    let manifest = manifest_with_setpoints(5.0, 10.0, 5.0, 10.0);
    let xml = fixture_xml_with_setpoints(41.0, 50.0, 41.0, 50.0);
    let steps = 24;
    let with_july_start = || {
        let mut config = multi_head_config(&xml, &manifest, steps, 8);
        config.settings.sim_config.start_time =
            chrono::DateTime::parse_from_rfc3339("2023-07-01T00:00:00-07:00")
                .expect("July start parses")
                .fixed_offset();
        config
    };
    let mut dwelling =
        Dwelling::from_config(with_july_start()).expect("the cooling dwelling builds");
    let mut cooling_delivered = false;
    for step in 0..steps {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("cooling step {step} fails: {err}"));
        assert_multi_head_step_conservation(&dwelling, &result, &format!("cooling step {step}"));
        cooling_delivered |= result.hvac_cooling_w > 1.0;
    }
    assert!(cooling_delivered, "the July window delivers cooling");
}

#[test]
fn multi_head_manifest_builder_and_permuted_assembly_conserve_end_to_end() {
    let xml = xml_without_heat_pump();
    let manifest = manifest_mini_split("MSHP-Manifest", false);
    let reversed_manifest = manifest_mini_split("MSHP-Manifest", true);
    assert_ne!(
        manifest, reversed_manifest,
        "the manifest head order is reversed"
    );
    let steps = 24;
    let config = multi_head_config(&xml, &manifest, steps, 8);
    let reversed_config = multi_head_config(&xml, &reversed_manifest, steps, 8);
    let mut direct = Dwelling::from_config(config.clone()).expect("manifest dwelling builds");
    let mut reversed =
        Dwelling::from_config(reversed_config).expect("reversed manifest dwelling builds");
    assert_eq!(
        direct.equipment().len(),
        1,
        "the manifest fixture carries the composite alone"
    );
    run_multi_head_pair(
        &mut direct,
        &mut reversed,
        steps,
        "manifest head permutation",
    );

    let builder = DwellingBlueprintBuilder::from_config(config).expect("blueprint builder builds");
    let blueprint = builder.freeze().expect("the multi-head blueprint freezes");
    let mut built = blueprint.build().expect("the multi-head blueprint builds");
    let mut direct_again = Dwelling::from_config(multi_head_config(&xml, &manifest, steps, 8))
        .expect("direct manifest dwelling builds");
    run_multi_head_pair(
        &mut built,
        &mut direct_again,
        steps,
        "blueprint builder assembly",
    );
}

#[test]
fn multi_head_zone_scoped_controls_reach_only_their_head_end_to_end() {
    let manifest = manifest_with_setpoints(25.0, 30.0, 25.0, 30.0);
    let xml = fixture_xml_with_setpoints(77.0, 86.0, 77.0, 86.0);
    let mut dwelling = Dwelling::from_config(multi_head_config(&xml, &manifest, 6, 8))
        .expect("the multi-head dwelling builds");
    let living = zone_id(&dwelling, "living");
    let bedroom = zone_id(&dwelling, "bedroom");
    dwelling.apply_control(
        "Multi Head Mini Split",
        ControlSignal::ZoneThermalSetpoint {
            zone: bedroom,
            heating_setpoint_c: Some(18.0),
            cooling_setpoint_c: Some(24.0),
            deadband_c: Some(1.5),
        },
    );
    dwelling
        .step()
        .expect("the zone-scoped setpoint step succeeds");
    let composite = composite_equipment(&dwelling);
    let living_setpoints = composite
        .per_zone_setpoints_c(living)
        .expect("living setpoints");
    let bedroom_setpoints = composite
        .per_zone_setpoints_c(bedroom)
        .expect("bedroom setpoints");
    assert_eq!(
        living_setpoints,
        (25.0, 30.0),
        "living head keeps its setpoints"
    );
    assert_eq!(
        bedroom_setpoints,
        (18.0, 24.0),
        "bedroom head takes the scoped setpoints"
    );

    dwelling.apply_control(
        "Multi Head Mini Split",
        ControlSignal::ZoneThermalSetpointDelta {
            zone: bedroom,
            heating_delta_c: Some(-1.0),
            cooling_delta_c: Some(-1.0),
        },
    );
    dwelling
        .step()
        .expect("the zone-scoped setpoint delta step succeeds");
    let composite = composite_equipment(&dwelling);
    assert_eq!(
        composite.per_zone_setpoints_c(living),
        Some((25.0, 30.0)),
        "the delta does not move the living head"
    );
    assert_eq!(
        composite.per_zone_setpoints_c(bedroom),
        Some((24.0, 29.0)),
        "the delta resolves against the scheduled pair for the bedroom head only"
    );
    let telemetry = dwelling.telemetry().expect("telemetry");
    for (zone, expected_heating, expected_cooling) in [(living, 25.0, 30.0), (bedroom, 24.0, 29.0)]
    {
        let index = telemetry
            .zone_ids
            .iter()
            .position(|candidate| *candidate == zone)
            .expect("zone present in telemetry");
        assert_eq!(telemetry.setpoint_heat_c[index], expected_heating);
        assert_eq!(telemetry.setpoint_cool_c[index], expected_cooling);
    }
}

fn autosized_multi_head_xml() -> String {
    let mut xml = fixture_xml();
    for block in [
        "<CoolingCapacity units=\"Btu/hr\">24000</CoolingCapacity>\n",
        "<HeatingCapacity units=\"Btu/hr\">24000</HeatingCapacity>\n",
        "                    <CoolingCapacity units=\"Btu/hr\">12000</CoolingCapacity>\n",
        "                    <HeatingCapacity units=\"Btu/hr\">12000</HeatingCapacity>\n",
        "                    <CoolingCapacity units=\"Btu/hr\">10000</CoolingCapacity>\n",
        "                    <HeatingCapacity units=\"Btu/hr\">10000</HeatingCapacity>\n",
    ] {
        assert!(xml.contains(block), "fixture carries {block:?}");
        xml = xml.replace(block, "");
    }
    xml
}

#[test]
fn multi_head_autosized_assembly_uses_terminal_sum_outdoor_capacity_end_to_end() {
    let manifest = manifest_with_setpoints(30.0, 35.0, 30.0, 35.0);
    let xml = autosized_multi_head_xml();
    let steps = 8;
    let config = multi_head_config_at(&xml, &manifest, steps, 8, 900);
    let mut dwelling = Dwelling::from_config(config).expect("autosized multi-head dwelling builds");
    let table = dwelling
        .multi_head_stage_table("Multi Head Mini Split")
        .expect("the post-autosize stage summary is exposed");
    assert!(table.cooling.autosize && table.heating.autosize);
    let cooling_heads: f64 = table.heads.iter().map(|head| head.cooling_capacity_w).sum();
    let heating_heads: f64 = table.heads.iter().map(|head| head.heating_capacity_w).sum();
    for (axis, head_sum, stage_capacities) in [
        ("cooling", cooling_heads, &table.cooling.stage_capacities_w),
        ("heating", heating_heads, &table.heating.stage_capacities_w),
    ] {
        let top = *stage_capacities.last().expect("autosized top stage");
        assert!(
            (top - head_sum).abs() <= 1e-6,
            "{axis}: terminal-sum outdoor top stage {top} must equal the head rated sum {head_sum}"
        );
    }
    let mut heating_delivered = false;
    for step in 0..steps {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("autosized step {step} fails: {err}"));
        assert_multi_head_step_conservation(&dwelling, &result, &format!("autosized step {step}"));
        heating_delivered |= result.hvac_heating_w > 1.0;
    }
    assert!(heating_delivered, "the autosized heating run delivers heat");
}
