//! End-to-end proof of the assembled multi-zone dwelling through the real
//! production entry point (`Dwelling::from_config` with a `zone_manifest`).
//!
//! The fixture combines real HPXML v4.0 geometry (slab, attic, weather,
//! schedule), a canonical manifest declaring two conditioned indoor zones
//! and one floating unconditioned indoor room, a closed multi-layer
//! partition, an open doorway, Kiva 2D ground coupling, and per-zone
//! `IdealHVAC` systems whose capacities are autosized by the simultaneous
//! multi-zone design-day solve.

mod common;

#[path = "../../../tests/support/multizone_fixture.rs"]
mod multizone_fixture;

use arrow::array::{Array, Float64Array, TimestampMillisecondArray};
use arrow::record_batch::RecordBatch;
use hares_core::{Dwelling, RunResult, StepResult};
use hares_envelope::THERMAL_SNAPSHOT_SCHEMA_VERSION;
use hares_types::{EndUse, ZoneId};

use multizone_fixture::{frame_report, multizone_dwelling};

/// Resolve a declared zone's dense id from the dwelling's canonical label
/// cache.
fn zone_id(dwelling: &Dwelling, key: &str) -> ZoneId {
    dwelling
        .zone_labels()
        .entries()
        .iter()
        .find(|entry| entry.key.as_str() == key)
        .unwrap_or_else(|| panic!("zone '{key}' must be present in the label cache"))
        .id
}

fn zone_temp(dwelling: &Dwelling, id: ZoneId) -> f64 {
    dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id == id)
        .unwrap_or_else(|| panic!("zone {id:?} must be in the environment"))
        .temperature_c
}

fn zone_humidity(dwelling: &Dwelling, id: ZoneId) -> f64 {
    dwelling
        .latest_env()
        .zones
        .iter()
        .find(|zone| zone.id == id)
        .unwrap_or_else(|| panic!("zone {id:?} must be in the environment"))
        .humidity_ratio
}

fn step_bitwise(actual: &StepResult, expected: &StepResult, label: &str) {
    common::assert_step_bitwise(actual, expected, label);
}

/// The floating-room and doorway checks shared by the direct run and the
/// post-restore comparison: the open doorway publishes a live exchange with
/// moisture and sensible flow, the floating room receives no conditioning,
/// and all three indoor zones carry distinct temperatures and humidity
/// ratios.
fn assert_coupled_multizone_state(dwelling: &Dwelling, label: &str) {
    let living = zone_id(dwelling, "living");
    let bedroom = zone_id(dwelling, "bedroom");
    let sunroom = zone_id(dwelling, "sunroom");
    let thermal = dwelling
        .latest_env()
        .domains
        .thermal
        .get()
        .expect("thermal domain update published");
    let exchange = thermal
        .interzone_exchanges
        .iter()
        .find(|exchange| exchange.connection_id == "living-sunroom-arch")
        .unwrap_or_else(|| panic!("{label}: doorway exchange published"));
    assert!(
        exchange.volume_flow_m3_s > 0.0 && exchange.mass_flow_kg_s > 0.0,
        "{label}: open doorway must carry a positive buoyancy flow: {exchange:?}"
    );
    assert!(
        exchange.sensible_w.abs() > 0.0,
        "{label}: open doorway must carry a nonzero sensible exchange: {exchange:?}"
    );
    let humidity = dwelling
        .latest_env()
        .domains
        .humidity
        .get()
        .expect("humidity domain update published");
    let moisture_exchange = humidity
        .interzone_exchanges
        .iter()
        .find(|exchange| exchange.connection_id == "living-sunroom-arch")
        .unwrap_or_else(|| panic!("{label}: humidity doorway exchange published"));
    assert_eq!(
        moisture_exchange.mass_flow_kg_s.to_bits(),
        exchange.mass_flow_kg_s.to_bits(),
        "{label}: humidity solve consumes the thermal step's frozen dry-air mass flow"
    );
    assert!(
        moisture_exchange
            .moisture_mass_flow_kg_s
            .is_some_and(|flow| flow != 0.0),
        "{label}: the humidity solver must publish a nonzero doorway moisture flow: \
         {moisture_exchange:?}"
    );

    let living_t = zone_temp(dwelling, living);
    let bedroom_t = zone_temp(dwelling, bedroom);
    let sunroom_t = zone_temp(dwelling, sunroom);
    for (name, temperature) in [
        ("living", living_t),
        ("bedroom", bedroom_t),
        ("sunroom", sunroom_t),
    ] {
        assert!(
            temperature.is_finite(),
            "{label}: {name} temperature must be finite"
        );
    }
    assert!(
        (living_t - sunroom_t).abs() > 1e-6 && (bedroom_t - sunroom_t).abs() > 1e-6,
        "{label}: the floating room must sit apart from each conditioned zone: \
         living={living_t}, bedroom={bedroom_t}, sunroom={sunroom_t}"
    );

    let living_w = zone_humidity(dwelling, living);
    let bedroom_w = zone_humidity(dwelling, bedroom);
    let sunroom_w = zone_humidity(dwelling, sunroom);
    assert!(
        (living_w - sunroom_w).abs() > 1e-9 || (bedroom_w - sunroom_w).abs() > 1e-9,
        "{label}: coupled moisture exchange must leave distinct zone humidity ratios: \
         living={living_w}, bedroom={bedroom_w}, sunroom={sunroom_w}"
    );

    let gains = dwelling.thermal_solver().component_gains();
    let bedroom_gains = gains
        .by_zone
        .iter()
        .find(|(zone, _)| *zone == bedroom)
        .unwrap_or_else(|| panic!("{label}: bedroom per-zone gains present"))
        .1;
    assert!(
        bedroom_gains.interzone_partition_heat_gain_w.abs() > 1e-9,
        "{label}: the closed living-bedroom partition must carry conductive heat: \
         {bedroom_gains:?}"
    );
    let sunroom_gains = gains
        .by_zone
        .iter()
        .find(|(zone, _)| *zone == sunroom)
        .unwrap_or_else(|| panic!("{label}: sunroom per-zone gains present"))
        .1;
    assert_eq!(
        sunroom_gains.hvac_heating_w, 0.0,
        "{label}: the floating room must receive no heating"
    );
    assert_eq!(
        sunroom_gains.hvac_cooling_w, 0.0,
        "{label}: the floating room must receive no cooling"
    );
}

fn report_digest(result: &RunResult) -> String {
    let mut digest = String::new();
    for report in &result.reports {
        digest.push_str(&report.name);
        digest.push('|');
        for batch in report.batches() {
            digest.push_str(&batch_digest(batch));
        }
    }
    digest
}

fn batch_digest(batch: &RecordBatch) -> String {
    let mut digest = format!("{}x{};", batch.num_rows(), batch.num_columns());
    let timestamps = batch
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMillisecondArray>()
        .expect("timestamp column");
    for row in 0..batch.num_rows() {
        digest.push_str(&format!("{},", timestamps.value(row)));
    }
    digest.push(';');
    for (column_index, column) in batch.columns().iter().enumerate().skip(1) {
        let values = column
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("column {column_index} must be f64"));
        for row in 0..values.len() {
            digest.push_str(&format!("{:x},", values.value(row).to_bits()));
        }
    }
    digest
}

fn metrics_digest(result: &RunResult) -> String {
    let metrics = result.metrics.as_ref().expect("the run requested metrics");
    format!("{metrics:?}")
}

/// The assembled multi-zone dwelling builds through `Dwelling::from_config`
/// with `zone_manifest`, autosizes each conditioned zone's ideal HVAC,
/// carries and evolves one Kiva 2D ground domain, couples all three indoor
/// zones through the open doorway and closed partition, and reports
/// per-zone metrics with the floating room excluded.
#[test]
fn assembled_multizone_dwelling_runs_end_to_end_through_from_config() {
    let mut dwelling = multizone_dwelling(8, true, vec![frame_report(6)]);
    let living = zone_id(&dwelling, "living");
    let bedroom = zone_id(&dwelling, "bedroom");
    let sunroom = zone_id(&dwelling, "sunroom");

    let labels = dwelling.zone_labels();
    let living_label = labels.entry(living).expect("living label entry").clone();
    let bedroom_label = labels.entry(bedroom).expect("bedroom label entry").clone();
    let sunroom_label = labels.entry(sunroom).expect("sunroom label entry").clone();
    assert_eq!(living_label.label, "Living");
    assert_eq!(bedroom_label.label, "Bedroom");
    assert_eq!(sunroom_label.label, "Sunroom");

    // Per-zone ideal HVAC: two capacity-free systems autosize to positive
    // nameplates on the two conditioned zones, and the floating room carries
    // no equipment.
    let ideal_equipment: Vec<_> = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.descriptor().equipment_type.as_ref() == "Ideal HVAC")
        .collect();
    assert_eq!(
        ideal_equipment.len(),
        2,
        "the fixture must carry one ideal HVAC per conditioned zone"
    );
    for (zone, name) in [(living, "living"), (bedroom, "bedroom")] {
        let equipment = ideal_equipment
            .iter()
            .find(|equipment| equipment.descriptor().zone == Some(zone))
            .unwrap_or_else(|| panic!("{name}: zone-bound ideal HVAC present"));
        let parameters = equipment.resolved_parameters();
        let heating = parameters
            .iter()
            .find(|parameter| parameter.name == "rated_capacity_w")
            .expect("ideal HVAC publishes rated_capacity_w")
            .value;
        let cooling = parameters
            .iter()
            .find(|parameter| parameter.name == "cooling_capacity_w")
            .expect("ideal HVAC publishes cooling_capacity_w")
            .value;
        assert!(
            heating.is_finite() && heating > 0.0,
            "{name}: autosized heating capacity must be positive, got {heating}"
        );
        assert!(
            cooling.is_finite() && cooling > 0.0,
            "{name}: autosized cooling capacity must be positive, got {cooling}"
        );
    }
    assert!(
        !dwelling.equipment().iter().any(|equipment| {
            let end_use = &equipment.descriptor().end_use;
            equipment.descriptor().zone == Some(sunroom)
                && (*end_use == EndUse::HVAC_HEATING || *end_use == EndUse::HVAC_COOLING)
        }),
        "the floating sunroom must not carry space-conditioning equipment"
    );

    // The closed partition resolves as a two-sided multi-layer construction,
    // and the open doorway exposes its resolved design-day sizing fraction.
    let model = dwelling.resolved_model();
    let partition = model
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "living-bedroom-partition")
        .expect("the closed living-bedroom partition resolves");
    assert!(
        !partition.same_zone,
        "the inter-zone partition is not an adiabatic party surface"
    );
    assert!(
        partition.layers.len() >= 3,
        "the partition keeps its full multi-layer RC stack: {:?}",
        partition.layers
    );
    let doorway = model
        .doorways
        .iter()
        .find(|doorway| doorway.connection_id == "living-sunroom-arch")
        .expect("the open doorway resolves");
    assert_eq!(doorway.sizing_open_fraction, 1.0);

    // Kiva 2D ground domain: one connected foundation group owns the slab
    // floor and evolves its soil state across the run.
    let domains = &dwelling.thermal_solver().config().ground_domains;
    assert_eq!(domains.len(), 1, "one connected slab foundation group");
    assert!(
        domains[0].domain.area_m2 > 0.0,
        "the ground domain carries the slab geometry"
    );
    let ground_before = dwelling
        .thermal_solver()
        .ground_domain(0)
        .expect("the solver owns the Kiva domain")
        .export_state()
        .cell_temperatures_c;

    let mut step_result = StepResult::default();
    let mut both_conditioned_delivered = [false, false];
    for step in 0..8 {
        dwelling
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("multi-zone step {step} fails: {err:?}"));
        let gains = dwelling.thermal_solver().component_gains();
        for (index, zone) in [living, bedroom].into_iter().enumerate() {
            if let Some((_, zone_gains)) = gains
                .by_zone
                .iter()
                .find(|(candidate, _)| *candidate == zone)
            {
                let delivered = zone_gains.hvac_heating_w + zone_gains.hvac_cooling_w;
                if delivered.abs() > 1e-6 {
                    both_conditioned_delivered[index] = true;
                }
            }
        }
        assert_coupled_multizone_state(&dwelling, &format!("step {step}"));
    }
    assert!(
        both_conditioned_delivered[0] && both_conditioned_delivered[1],
        "both conditioned zones must receive simultaneous ideal HVAC delivery during the run"
    );

    // The Kiva soil state moves off its initial field under the step flux.
    let ground_after = dwelling
        .thermal_solver()
        .ground_domain(0)
        .expect("the solver owns the Kiva domain")
        .export_state()
        .cell_temperatures_c;
    assert_eq!(ground_after.len(), ground_before.len());
    assert!(
        ground_after
            .iter()
            .zip(&ground_before)
            .any(|(after, before)| after.to_bits() != before.to_bits()),
        "the Kiva ground domain must evolve across the run"
    );

    // The two conditioned zones are held near their distinct declared
    // setpoints while the floating room drifts.
    let living_t = zone_temp(&dwelling, living);
    let bedroom_t = zone_temp(&dwelling, bedroom);
    let sunroom_t = zone_temp(&dwelling, sunroom);
    assert!(
        (living_t - 18.0).abs() < 2.0,
        "living should sit near its 18 C heating setpoint, got {living_t}"
    );
    assert!(
        (bedroom_t - 20.0).abs() < 1.0,
        "bedroom should sit near its 20 C degenerate comfort band, got {bedroom_t}"
    );
    assert!(
        (bedroom_t - living_t).abs() > 1.0,
        "the two conditioned zones must hold distinct setpoints: \
         living={living_t}, bedroom={bedroom_t}"
    );
    assert!(
        (sunroom_t - living_t).abs() > 0.05 && (sunroom_t - bedroom_t).abs() > 1.0,
        "the floating room must float away from both conditioned setpoints: \
         living={living_t}, sunroom={sunroom_t}, bedroom={bedroom_t}"
    );

    let result = dwelling.finish().expect("the multi-zone run finishes");
    let metrics = result.metrics.as_ref().expect("metrics requested");
    assert_eq!(metrics.zone_metrics.len(), 4);
    let living_metrics = metrics
        .zone_metrics
        .get("living")
        .expect("living metrics entry");
    assert!(living_metrics.is_conditioned && living_metrics.served_by_hvac);
    assert!(living_metrics.floor_area_m2 > 0.0);
    assert!(living_metrics.comfort_hours.is_some());
    assert!(living_metrics.unmet_load_hours.is_some());
    let bedroom_metrics = metrics
        .zone_metrics
        .get("bedroom")
        .expect("bedroom metrics entry");
    assert!(bedroom_metrics.is_conditioned && bedroom_metrics.served_by_hvac);
    assert!(bedroom_metrics.comfort_hours.is_some());
    let living_loads = living_metrics
        .envelope_loads_kwh
        .as_ref()
        .expect("living per-zone envelope loads");
    assert!(
        living_loads.interzone_partition_kwh.abs() > 0.0,
        "living interzone partition transfer must be nonzero, got {}",
        living_loads.interzone_partition_kwh
    );
    let bedroom_loads = bedroom_metrics
        .envelope_loads_kwh
        .as_ref()
        .expect("bedroom per-zone envelope loads");
    assert!(
        bedroom_loads.interzone_partition_kwh.abs() > 0.0,
        "bedroom interzone partition transfer must be nonzero, got {}",
        bedroom_loads.interzone_partition_kwh
    );
    let sunroom_metrics = metrics
        .zone_metrics
        .get("sunroom")
        .expect("sunroom metrics entry");
    assert!(!sunroom_metrics.is_conditioned);
    assert!(!sunroom_metrics.served_by_hvac);
    assert_eq!(sunroom_metrics.comfort_hours, None);
    assert_eq!(sunroom_metrics.unmet_load_hours, None);
    let sunroom_loads = sunroom_metrics
        .envelope_loads_kwh
        .as_ref()
        .expect("sunroom per-zone envelope loads");
    assert!(
        sunroom_loads.interzone_sensible_kwh.abs() > 0.0,
        "sunroom doorway sensible transfer must be nonzero, got {}",
        sunroom_loads.interzone_sensible_kwh
    );
    assert!(
        living_loads.interzone_sensible_kwh.abs() > 0.0,
        "living doorway sensible transfer must be nonzero, got {}",
        living_loads.interzone_sensible_kwh
    );
    assert_eq!(
        metrics.worst_zone_unmet_load_hours,
        metrics
            .zone_metrics
            .values()
            .filter_map(|zone| zone.unmet_load_hours)
            .reduce(f64::max)
    );
    let report = &result.reports[0];
    assert_eq!(report.rows, 8, "the frame report records every step");
    let column_names = report.batches()[0]
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().as_str().to_string())
        .collect::<Vec<_>>();
    for label in ["Living", "Bedroom", "Sunroom"] {
        let expected = format!("Temperature - {label} (C)");
        assert!(
            column_names.iter().any(|name| name == &expected),
            "multi-zone frame schema must carry the '{expected}' column: {column_names:?}"
        );
    }
}

/// A mid-run checkpoint taken after two steps on the assembled multi-zone
/// dwelling restores bitwise-identically into a freshly built dwelling,
/// including the Kiva ground domain, doorway mixing records, per-zone
/// metrics, and the first post-restore simultaneous ideal-HVAC solve.
#[test]
fn multizone_checkpoint_restore_preserves_frames_exchanges_ground_and_ideal_solve() {
    let mut continuous = multizone_dwelling(6, true, vec![frame_report(6)]);
    let mut step_result = StepResult::default();
    for step in 0..2 {
        continuous
            .step_into(&mut step_result)
            .unwrap_or_else(|err| panic!("continuous pre-checkpoint step {step}: {err:?}"));
    }

    let checkpoint = continuous
        .save_checkpoint()
        .expect("multi-zone checkpoint saves");
    assert_eq!(checkpoint.format_version, hares_core::CHECKPOINT_VERSION);
    assert_eq!(
        checkpoint.thermal.schema_version,
        THERMAL_SNAPSHOT_SCHEMA_VERSION
    );
    assert_eq!(
        checkpoint.thermal.last_mixing.len(),
        1,
        "the checkpoint carries the doorway mixing record"
    );
    assert!(
        checkpoint.thermal.last_mixing[0].h_mix_w_k > 0.0,
        "the saved doorway record carries a live sensible conductance"
    );
    assert_eq!(
        checkpoint.thermal.ground_domains.len(),
        1,
        "the checkpoint carries the Kiva ground domain"
    );
    let saved_ground = &checkpoint.thermal.ground_domains[0];
    assert!(
        !saved_ground.state.cell_temperatures_c.is_empty(),
        "the saved ground domain carries its soil cells"
    );
    assert!(
        checkpoint
            .metrics
            .as_ref()
            .is_some_and(|metrics| !metrics.plan.zone_inputs.is_empty()
                && !metrics.accumulators.zone_accumulators.is_empty()),
        "the saved metrics snapshot carries the per-zone plan and accumulators"
    );

    let mut restored = multizone_dwelling(6, true, vec![frame_report(6)]);
    restored
        .load_checkpoint(checkpoint)
        .expect("multi-zone checkpoint restores");

    let living = zone_id(&restored, "living");
    let bedroom = zone_id(&restored, "bedroom");
    let sunroom = zone_id(&restored, "sunroom");
    let mut post_restore_delivery = [false, false];
    for step in 2..6 {
        let expected = continuous
            .step()
            .unwrap_or_else(|err| panic!("continuous step {step}: {err:?}"));
        let actual = restored
            .step()
            .unwrap_or_else(|err| panic!("restored step {step}: {err:?}"));
        step_bitwise(&actual, &expected, &format!("post-restore step {step}"));
        assert_coupled_multizone_state(&restored, &format!("post-restore step {step}"));

        let continuous_exchange = continuous
            .latest_env()
            .domains
            .thermal
            .get()
            .and_then(|update| {
                update
                    .interzone_exchanges
                    .iter()
                    .find(|exchange| exchange.connection_id == "living-sunroom-arch")
            })
            .expect("continuous publishes the doorway exchange");
        let restored_exchange = restored
            .latest_env()
            .domains
            .thermal
            .get()
            .and_then(|update| {
                update
                    .interzone_exchanges
                    .iter()
                    .find(|exchange| exchange.connection_id == "living-sunroom-arch")
            })
            .expect("restored publishes the doorway exchange");
        assert_eq!(
            restored_exchange.volume_flow_m3_s.to_bits(),
            continuous_exchange.volume_flow_m3_s.to_bits()
        );
        assert_eq!(
            restored_exchange.mass_flow_kg_s.to_bits(),
            continuous_exchange.mass_flow_kg_s.to_bits()
        );
        assert_eq!(
            restored_exchange.sensible_w.to_bits(),
            continuous_exchange.sensible_w.to_bits()
        );
        let continuous_moisture = continuous
            .latest_env()
            .domains
            .humidity
            .get()
            .and_then(|update| {
                update
                    .interzone_exchanges
                    .iter()
                    .find(|exchange| exchange.connection_id == "living-sunroom-arch")
            })
            .and_then(|exchange| exchange.moisture_mass_flow_kg_s)
            .expect("continuous publishes the doorway moisture flow");
        let restored_moisture = restored
            .latest_env()
            .domains
            .humidity
            .get()
            .and_then(|update| {
                update
                    .interzone_exchanges
                    .iter()
                    .find(|exchange| exchange.connection_id == "living-sunroom-arch")
            })
            .and_then(|exchange| exchange.moisture_mass_flow_kg_s)
            .expect("restored publishes the doorway moisture flow");
        assert_eq!(
            restored_moisture.to_bits(),
            continuous_moisture.to_bits(),
            "post-restore step {step}: doorway moisture flow bits"
        );
        assert_eq!(
            restored.latest_env().zones.len(),
            continuous.latest_env().zones.len()
        );
        for (restored_zone, continuous_zone) in restored
            .latest_env()
            .zones
            .iter()
            .zip(&continuous.latest_env().zones)
        {
            assert_eq!(restored_zone.id, continuous_zone.id);
            assert_eq!(
                restored_zone.temperature_c.to_bits(),
                continuous_zone.temperature_c.to_bits(),
                "zone {:?} temperature bits",
                restored_zone.id
            );
            assert_eq!(
                restored_zone.humidity_ratio.to_bits(),
                continuous_zone.humidity_ratio.to_bits(),
                "zone {:?} humidity bits",
                restored_zone.id
            );
        }
        let restored_ground = restored
            .thermal_solver()
            .ground_domain(0)
            .expect("restored Kiva domain")
            .export_state();
        let continuous_ground = continuous
            .thermal_solver()
            .ground_domain(0)
            .expect("continuous Kiva domain")
            .export_state();
        assert_eq!(
            restored_ground.cell_temperatures_c.len(),
            continuous_ground.cell_temperatures_c.len()
        );
        for (restored_cell, continuous_cell) in restored_ground
            .cell_temperatures_c
            .iter()
            .zip(&continuous_ground.cell_temperatures_c)
        {
            assert_eq!(
                restored_cell.to_bits(),
                continuous_cell.to_bits(),
                "post-restore step {step}: Kiva soil cell drift"
            );
        }
        assert_eq!(
            restored_ground.pending_interface_temperatures_c.len(),
            continuous_ground.pending_interface_temperatures_c.len()
        );
        for (restored_cell, continuous_cell) in restored_ground
            .pending_interface_temperatures_c
            .iter()
            .zip(&continuous_ground.pending_interface_temperatures_c)
        {
            assert_eq!(
                restored_cell.to_bits(),
                continuous_cell.to_bits(),
                "post-restore step {step}: Kiva interface temperature drift"
            );
        }

        // The first post-restore step must run the simultaneous ideal-HVAC
        // solve for both conditioned zones and leave the floating room out.
        let gains = restored.thermal_solver().component_gains();
        for (index, zone) in [living, bedroom].into_iter().enumerate() {
            let zone_gains = gains
                .by_zone
                .iter()
                .find(|(candidate, _)| *candidate == zone)
                .unwrap_or_else(|| panic!("restored per-zone gains for {zone:?}"))
                .1;
            let delivered = zone_gains.hvac_heating_w + zone_gains.hvac_cooling_w;
            if step == 2 && delivered.abs() > 1e-6 {
                post_restore_delivery[index] = true;
            }
            if step == 2 && index == 0 {
                assert!(
                    zone_gains.hvac_heating_w > 1e-6,
                    "the first post-restore step must heat the living zone: {zone_gains:?}"
                );
            }
            if step == 2 && index == 1 {
                assert!(
                    zone_gains.hvac_cooling_w < -1e-6,
                    "the first post-restore step must cool the bedroom zone: {zone_gains:?}"
                );
            }
        }
        let sunroom_gains = gains
            .by_zone
            .iter()
            .find(|(candidate, _)| *candidate == sunroom)
            .expect("restored sunroom per-zone gains")
            .1;
        assert_eq!(sunroom_gains.hvac_heating_w, 0.0);
        assert_eq!(sunroom_gains.hvac_cooling_w, 0.0);
    }
    assert!(
        post_restore_delivery[0] && post_restore_delivery[1],
        "the first post-restore step must deliver ideal HVAC to both conditioned zones"
    );

    let restored_result = restored.finish().expect("restored run finishes");
    let continuous_result = continuous.finish().expect("continuous run finishes");
    assert_eq!(
        metrics_digest(&restored_result),
        metrics_digest(&continuous_result),
        "post-restore per-zone metrics must match the continuous run bitwise"
    );
    assert_eq!(
        report_digest(&restored_result),
        report_digest(&continuous_result),
        "post-restore output frames must match the continuous run bitwise"
    );
    assert_eq!(
        restored_result.metrics.as_ref().unwrap().zone_metrics.len(),
        4,
        "restored metrics keep every modelled zone"
    );
}

#[test]
fn multizone_separate_heating_and_cooling_units_on_one_zone_step_through_summer() {
    use common::cz2a_config;
    use hares_input::{InputSource, SimulationConfig};
    use std::sync::Arc;

    let xml = multizone_fixture::cz2a_xml_text().replace(
        "<SystemIdentifier id='WholeVentilationFan'/>",
        "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref=\"living\"/>",
    );
    let mut config = cz2a_config(72 * 3600, 900, None);
    let mut sim: SimulationConfig =
        serde_json::from_value(serde_json::to_value(&config.settings.sim_config).unwrap()).unwrap();
    sim.start_time =
        chrono::DateTime::parse_from_rfc3339("2023-07-15T00:00:00-07:00").expect("valid timestamp");
    config.settings.sim_config = sim;
    config.hpxml = InputSource::Text(Arc::from(xml));
    config.zone_manifest = Some(InputSource::Text(Arc::from(
        multizone_fixture::living_sunroom_manifest(24.0),
    )));
    let mut dwelling = Dwelling::from_config(config).expect("dwelling builds");
    let living = zone_id(&dwelling, "living");
    let sunroom = zone_id(&dwelling, "sunroom");
    let mut max_cooling_w = 0.0_f64;
    let mut living_temps = Vec::new();
    let mut sunroom_temps = Vec::new();
    for step in 0..96 {
        let result = dwelling
            .step()
            .unwrap_or_else(|err| panic!("summer step {step} must succeed: {err}"));
        max_cooling_w = max_cooling_w.max(result.hvac_cooling_w);
        let living_t = result
            .zone_temperatures_c
            .iter()
            .find(|(id, _)| *id == living)
            .map(|(_, t)| *t)
            .expect("living temperature recorded");
        let sunroom_t = result
            .zone_temperatures_c
            .iter()
            .find(|(id, _)| *id == sunroom)
            .map(|(_, t)| *t)
            .expect("sunroom temperature recorded");
        living_temps.push(living_t);
        sunroom_temps.push(sunroom_t);
    }
    assert!(
        max_cooling_w > 0.0,
        "the summer cooling system must deliver cooling at some step"
    );
    let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
    let living_mean = mean(&living_temps);
    let living_max = living_temps
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let sunroom_variation = sunroom_temps
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max)
        - sunroom_temps.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(
        (living_mean - 24.0).abs() < 1.5,
        "the served living zone must regulate near its 24 C cooling setpoint, got mean {living_mean}"
    );
    assert!(
        living_max < 25.0,
        "the cooling system must cap the living peak near the 24 C setpoint, got {living_max}"
    );
    assert!(
        sunroom_variation > 0.0,
        "the floating sunroom must drift freely without conditioning"
    );
    let result = dwelling.finish().expect("the summer run finishes");
    let metrics = result.metrics.as_ref().expect("metrics requested");
    let living_metrics = metrics
        .zone_metrics
        .get("living")
        .expect("living metrics entry");
    assert!(living_metrics.is_conditioned && living_metrics.served_by_hvac);
    assert!(living_metrics.comfort_hours.is_some());
    assert!(
        living_metrics
            .envelope_loads_kwh
            .as_ref()
            .is_some_and(|loads| loads.hvac_cooling_kwh.abs() > 0.0),
        "the living metrics must report nonzero cooling energy"
    );
    let sunroom_metrics = metrics
        .zone_metrics
        .get("sunroom")
        .expect("sunroom metrics entry");
    assert!(!sunroom_metrics.is_conditioned);
    assert_eq!(sunroom_metrics.comfort_hours, None);
    assert!(
        sunroom_metrics
            .envelope_loads_kwh
            .as_ref()
            .is_some_and(
                |loads| loads.hvac_cooling_kwh.is_finite() && loads.hvac_cooling_kwh.abs() < 1e-12
            ),
        "the unconditioned sunroom metrics must stay finite with no cooling delivered"
    );
}

#[test]
fn legacy_indoor_envelope_totals_exclude_floating_unconditioned_zones() {
    let mut dwelling = multizone_dwelling(8, true, vec![frame_report(6)]);
    let living = zone_id(&dwelling, "living");
    let bedroom = zone_id(&dwelling, "bedroom");
    let sunroom = zone_id(&dwelling, "sunroom");

    let mut step_result = StepResult::default();
    for _ in 0..4 {
        dwelling.step_into(&mut step_result).expect("step succeeds");
    }

    let gains = dwelling.thermal_solver().component_gains();
    let by_zone = |id: ZoneId| {
        gains
            .by_zone
            .iter()
            .find(|(zone, _)| *zone == id)
            .unwrap_or_else(|| panic!("zone {id:?} gains present"))
            .1
    };
    let living_gains = by_zone(living);
    let bedroom_gains = by_zone(bedroom);
    let sunroom_gains = by_zone(sunroom);

    // Precondition: the floating sunroom carries active internal-mass and
    // internal-gain transfers so an all-zone sum differs from a
    // conditioned-only sum.
    assert!(
        sunroom_gains.internal_gain_w.abs() > 1.0
            && sunroom_gains.internal_mass_heat_gain_w.abs() > 1.0,
        "floating sunroom must carry active envelope gains to test exclusion: {sunroom_gains:?}"
    );

    let conditioned_internal_mass =
        living_gains.internal_mass_heat_gain_w + bedroom_gains.internal_mass_heat_gain_w;
    let conditioned_internal_gain = living_gains.internal_gain_w + bedroom_gains.internal_gain_w;
    let conditioned_wall = living_gains.wall_heat_gain_w + bedroom_gains.wall_heat_gain_w;
    let conditioned_infiltration = living_gains.infiltration_w + bedroom_gains.infiltration_w;
    let conditioned_floor = living_gains.floor_heat_gain_w + bedroom_gains.floor_heat_gain_w;
    let conditioned_roof = living_gains.roof_heat_gain_w + bedroom_gains.roof_heat_gain_w;
    let conditioned_window = living_gains.window_heat_gain_w + bedroom_gains.window_heat_gain_w;

    assert!(
        (gains.internal_gain_w - conditioned_internal_gain).abs() < 1e-9,
        "legacy internal gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.internal_gain_w,
        conditioned_internal_gain,
        sunroom_gains.internal_gain_w
    );
    assert!(
        (gains.internal_mass_heat_gain_w - conditioned_internal_mass).abs() < 1e-9,
        "legacy internal mass gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.internal_mass_heat_gain_w,
        conditioned_internal_mass,
        sunroom_gains.internal_mass_heat_gain_w
    );
    assert!(
        (gains.wall_heat_gain_w - conditioned_wall).abs() < 1e-9,
        "legacy wall gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.wall_heat_gain_w,
        conditioned_wall,
        sunroom_gains.wall_heat_gain_w
    );
    assert!(
        (gains.infiltration_w - conditioned_infiltration).abs() < 1e-9,
        "legacy infiltration gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.infiltration_w,
        conditioned_infiltration,
        sunroom_gains.infiltration_w
    );
    assert!(
        (gains.floor_heat_gain_w - conditioned_floor).abs() < 1e-9,
        "legacy floor gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.floor_heat_gain_w,
        conditioned_floor,
        sunroom_gains.floor_heat_gain_w
    );
    assert!(
        (gains.roof_heat_gain_w - conditioned_roof).abs() < 1e-9,
        "legacy roof gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.roof_heat_gain_w,
        conditioned_roof,
        sunroom_gains.roof_heat_gain_w
    );
    assert!(
        (gains.window_heat_gain_w - conditioned_window).abs() < 1e-9,
        "legacy window gain must sum conditioned zones only: aggregate={} vs conditioned={} (sunroom={})",
        gains.window_heat_gain_w,
        conditioned_window,
        sunroom_gains.window_heat_gain_w
    );

    let result = dwelling.finish().expect("dwelling finishes");
    let metrics = result.metrics.as_ref().expect("metrics present");
    let aggregate_env = metrics
        .envelope_loads_kwh
        .as_ref()
        .expect("aggregate envelope loads present");
    let living_env = metrics
        .zone_metrics
        .get("living")
        .and_then(|z| z.envelope_loads_kwh.as_ref())
        .expect("living envelope loads");
    let bedroom_env = metrics
        .zone_metrics
        .get("bedroom")
        .and_then(|z| z.envelope_loads_kwh.as_ref())
        .expect("bedroom envelope loads");
    let conditioned_internal_gains_kwh =
        living_env.internal_gains_kwh + bedroom_env.internal_gains_kwh;
    assert!(
        (aggregate_env.internal_gains_kwh - conditioned_internal_gains_kwh).abs() < 1e-9,
        "aggregate RunMetrics.envelope_loads_kwh must exclude floating unconditioned zones: \
         aggregate={} kWh vs conditioned={} kWh",
        aggregate_env.internal_gains_kwh,
        conditioned_internal_gains_kwh
    );
}
