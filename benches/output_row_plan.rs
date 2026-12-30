//! The per-step output column access and the dense telemetry hot path.
//!
//! The `output_row_plan` group does one step's worth of output work on the
//! verbosity-2 schema of a small single-family model: the before side fills
//! the reused row buffer the way `record_step` filled its roster-held
//! `record_scratch` and resolves every column name the step path touches
//! (hits and misses alike, the envelope gain names included); the after
//! side begins the frozen plan's row and writes the same hit slots by
//! index. Both sides observe the whole row, so no side's write work can be
//! dead-store eliminated.
//!
//! The `output_row_plan/telemetry` group measures the dense telemetry hot
//! path itself across realistic channel counts: a small equipment map, a
//! medium multi-equipment map, and a large dwelling-level map. Each case
//! runs one operation per registered channel and reports the per-channel
//! cost, so the N-shaped scaling of the keyed read/write, the slot-cache
//! read, the cached write, and the shared-schema snapshot copy is visible
//! side by side. Every read and write is observed through `black_box`.

use std::collections::HashMap;
use std::hint::black_box;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use hares_input::Selection;
use hares_output::{RowPlan, SchemaSurface, build_schema_for_specs};
use hares_types::{Telemetry, TelemetrySlotCache, ZoneId};

/// The column names the step path touches every step at verbosity 2: the
/// dwelling-level context columns plus every envelope gain name (at this
/// verbosity most resolve to nothing, and the miss is a lookup too).
const STEP_LOOKUPS: &[&str] = &[
    "Total Electric Power (kW)",
    "Total Gas Power (therms/hour)",
    "Total Reactive Power (kVAR)",
    "Indoor Temperature (C)",
    "Outdoor Dry Bulb (C)",
    "Window Transmitted Solar Gain (W)",
    "Infiltration Heat Gain - Indoor (W)",
    "Forced Ventilation Heat Gain - Indoor (W)",
    "Natural Ventilation Heat Gain - Indoor (W)",
    "Net Sensible Heat Gain - Indoor (W)",
    "Internal Heat Gain - Indoor (W)",
    "Interior LWR Exchange - Indoor (W)",
    "Opaque Surface Heat Gain - Indoor (W)",
    "Duct Loss Heat Gain - Indoor (W)",
    "Roof Heat Gain - Indoor (W)",
    "Floor Heat Gain - Indoor (W)",
    "Wall Heat Gain - Indoor (W)",
    "Window Heat Gain - Indoor (W)",
    "Internal Mass Heat Gain - Indoor (W)",
    "HVAC Heating Delivered (W)",
    "HVAC Cooling Delivered (W)",
    "Zone Air Heat Balance Residual (W)",
    "Temperature - Ground (C)",
    "Hot Water Mains Temperature (C)",
    "Scheduled Heating Setpoint (C)",
    "Scheduled Cooling Setpoint (C)",
    "Runtime Heating Setpoint (C)",
    "Runtime Cooling Setpoint (C)",
];

fn bench_output_row_plan(c: &mut Criterion) {
    let specs: Vec<hares_input::EquipmentSpec> = [
        ("Heat Pump Heater", hares_types::FuelType::Electric),
        ("Electric Water Heater", hares_types::FuelType::Electric),
        ("Battery", hares_types::FuelType::Electric),
        ("EV", hares_types::FuelType::Electric),
        ("PV", hares_types::FuelType::Electric),
        ("Clothes Washer", hares_types::FuelType::Electric),
    ]
    .into_iter()
    .map(|(name, fuel_type)| hares_input::EquipmentSpec {
        distribution_system_idref: None,
        instance_name: None,
        name: name.to_string(),
        fuel_type,
        parameters: serde_json::Map::new(),
        zip_params: None,
        typed_overrides: serde_json::Map::new(),
        typed_config: None,
        system_id: None,
        related_hvac_idref: None,
        primary_role: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        zone_key: None,
        head_zone_keys: Vec::new(),
    })
    .collect();
    let zones = vec![
        (ZoneId(1), "Indoor".to_string()),
        (ZoneId(2), "Attic".to_string()),
    ];
    let schema = build_schema_for_specs(&specs, 2, &zones);
    // The name-to-position map the step path looked up, as the freeze-time
    // builder derives it from the schema.
    let column_index: HashMap<String, usize> = schema
        .fields()
        .iter()
        .skip(1)
        .enumerate()
        .map(|(idx, field)| (field.name().clone(), idx))
        .collect();
    // The frozen plan's positions, resolved once from the same names.
    let frozen: Vec<usize> = STEP_LOOKUPS
        .iter()
        .filter_map(|name| column_index.get(*name).copied())
        .collect();

    let mut group = c.benchmark_group("output_row_plan");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    // One step's rows are consumed whole by the recorder's push, so both
    // sides observe the whole row: an xor over the value bits, every slot
    // read. Observing one slot lets the compiler drop the stores nothing
    // reads, including the fill each side's step begins with.
    fn observe(row: &[f64]) -> u64 {
        row.iter().map(|v| v.to_bits()).fold(0u64, |a, b| a ^ b)
    }

    group.bench_function("per_step_hash_lookup", |b| {
        // The old step path reused one roster-held buffer across steps
        // (`record_scratch.fill(0.0)`), so the fill is the only work the
        // before side pays for the row: no allocation.
        let mut row = vec![0.0; column_index.len()];
        b.iter(|| {
            row.fill(0.0);
            for name in STEP_LOOKUPS {
                if let Some(&idx) = column_index.get(black_box(*name)) {
                    row[idx] = 1.0;
                }
            }
            black_box(observe(&row));
        })
    });

    group.bench_function("frozen_row_plan_write", move |b| {
        let mut row_plan = RowPlan::build(&[Selection::Verbosity(2)], &SchemaSurface::new(&schema))
            .expect("row plan builds");
        b.iter(|| {
            row_plan.begin_row(0);
            let mut writer = row_plan.writer();
            for &idx in &frozen {
                // The producer's write path: the value is SI, the slot's
                // declared unit converts it once.
                writer.write(idx, 1.0);
            }
            black_box(observe(row_plan.row()));
        })
    });

    group.finish();
}

/// The channel counts the telemetry group measures: a small equipment map, a
/// medium multi-equipment map, and a large dwelling-level map. The same
/// three shapes run every operation so the per-channel cost of the keyed
/// path, the cached path, and the shared-schema copy compare directly.
const TELEMETRY_CHANNEL_COUNTS: &[usize] = &[16, 64, 256];

/// The dense telemetry hot path across realistic channel counts.
///
/// `set` and `get` pay the keyed hash on every channel, the slot-cache read
/// and the two cached writes resolve each channel once and then pay a dense
/// index, and `clone_from` copies the values under a shared schema (the
/// steady-state snapshot: the producer and its snapshot agree on the key
/// set, so the copy never rehashes or clones a key).
fn bench_telemetry(c: &mut Criterion) {
    let mut group = c.benchmark_group("output_row_plan/telemetry");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    for &channel_count in TELEMETRY_CHANNEL_COUNTS {
        group.throughput(Throughput::Elements(channel_count as u64));

        let keys: Vec<String> = (0..channel_count)
            .map(|index| format!("telemetry_channel_{index}"))
            .collect();
        let mut telemetry = Telemetry::with_capacity(channel_count);
        for key in &keys {
            telemetry.insert(key.clone(), 0.0);
        }

        // The keyed write: one hash per channel per step.
        group.bench_with_input(
            BenchmarkId::new("set", channel_count),
            &channel_count,
            |b, _| {
                let mut telemetry = telemetry.clone();
                b.iter(|| {
                    for key in &keys {
                        telemetry.set(black_box(key.as_str()), 1.0);
                    }
                    black_box(&telemetry);
                });
            },
        );

        // The keyed read: one hash per channel per step.
        group.bench_with_input(
            BenchmarkId::new("get", channel_count),
            &channel_count,
            |b, _| {
                b.iter(|| {
                    let mut observed = 0.0;
                    for key in &keys {
                        observed +=
                            black_box(telemetry.get(black_box(key.as_str()))).unwrap_or(0.0);
                    }
                    black_box(observed);
                });
            },
        );

        // The consumer read through one slot cache per channel: the first
        // read resolves the channel, every later read is a dense index.
        group.bench_with_input(
            BenchmarkId::new("slot_cache_get", channel_count),
            &channel_count,
            |b, _| {
                let mut caches = vec![TelemetrySlotCache::default(); channel_count];
                for (cache, key) in caches.iter_mut().zip(&keys) {
                    black_box(cache.get(&telemetry, key));
                }
                b.iter(|| {
                    let mut observed = 0.0;
                    for (cache, key) in caches.iter_mut().zip(&keys) {
                        observed += black_box(cache.get(&telemetry, black_box(key.as_str())))
                            .unwrap_or(0.0);
                    }
                    black_box(observed);
                });
            },
        );

        // The producer write through one slot cache per channel: the cache
        // is warmed first, so the timed loop is the dense-store fast path.
        group.bench_with_input(
            BenchmarkId::new("set_cached", channel_count),
            &channel_count,
            |b, _| {
                let mut telemetry = telemetry.clone();
                let mut caches = vec![TelemetrySlotCache::default(); channel_count];
                for (cache, key) in caches.iter_mut().zip(&keys) {
                    telemetry.set_cached(cache, key, 0.0);
                }
                b.iter(|| {
                    for (cache, key) in caches.iter_mut().zip(&keys) {
                        telemetry.set_cached(cache, black_box(key.as_str()), 1.0);
                    }
                    black_box(&telemetry);
                });
            },
        );

        // The keyless cached write: the caller formatted no key, so the
        // fast path is a dense store and the `false` fallback is untaken.
        group.bench_with_input(
            BenchmarkId::new("try_set_cached", channel_count),
            &channel_count,
            |b, _| {
                let mut telemetry = telemetry.clone();
                let mut caches = vec![TelemetrySlotCache::default(); channel_count];
                for (cache, key) in caches.iter_mut().zip(&keys) {
                    telemetry.set_cached(cache, key, 0.0);
                }
                b.iter(|| {
                    let mut applied = 0usize;
                    for cache in &caches {
                        if telemetry.try_set_cached(black_box(cache), 1.0) {
                            applied += 1;
                        }
                    }
                    black_box(applied);
                });
            },
        );

        // The steady-state snapshot: both maps share the schema `Arc`, so
        // the copy is a single `copy_from_slice` of the values.
        group.bench_with_input(
            BenchmarkId::new("clone_from", channel_count),
            &channel_count,
            |b, _| {
                let source = telemetry.clone();
                let mut destination = source.clone();
                b.iter(|| {
                    destination.clone_from(black_box(&source));
                    black_box(&destination);
                });
            },
        );
    }

    group.finish();
}

criterion_group!(benches, bench_output_row_plan, bench_telemetry);
criterion_main!(benches);
