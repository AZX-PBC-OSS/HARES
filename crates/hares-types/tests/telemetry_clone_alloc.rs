//! The snapshot types' `clone_from` paths allocate nothing when the
//! destination already holds the source's shape, and always copy the
//! latches. This is a separate test binary because `#[global_allocator]`
//! applies to the whole binary: the counts must come from the counting
//! allocator, not from an uninstrumented process.

use std::hint::black_box;

use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{
    DomainId, DomainUpdate, InterzoneExchange, THERMAL, Telemetry, TelemetryField, ZoneId,
};

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn telemetry_with_keys(keys: &[&str], offset: f64) -> Telemetry {
    keys.iter()
        .enumerate()
        .map(|(i, key)| (key.to_string(), offset + i as f64))
        .collect()
}

/// A fresh map with the given keys, then a rejected non-finite write: the
/// `(key, value)` lands in the non-finite latch and the value is untouched.
fn telemetry_latched_non_finite(key: &str) -> Telemetry {
    let mut t = telemetry_with_keys(&[key], 1.0);
    t.insert(key.to_string(), f64::NAN);
    t
}

/// A fresh map with the given keys, then a `set` of an unregistered key:
/// the unknown-key latch holds the first such name.
fn telemetry_latched_unknown_key(key: &str) -> Telemetry {
    let mut t = telemetry_with_keys(&["power_kw"], 1.0);
    t.set(key, 2.0);
    t
}

fn allocations_of_clone_from(dst: &mut Telemetry, src: &Telemetry) -> u64 {
    black_box(&dst);
    let before = thread_allocations().expect("the test installs the counting allocator");
    dst.clone_from(src);
    let after = thread_allocations().expect("the test installs the counting allocator");
    after - before
}

fn assert_latches_match(dst: &Telemetry, src: &Telemetry) {
    // The non-finite latch carries NaN, which is never equal to itself:
    // compare the key and the bit pattern.
    let latch = |t: &Telemetry| {
        t.non_finite_latch()
            .map(|(key, value)| (key.clone(), value.to_bits()))
    };
    assert_eq!(
        latch(dst),
        latch(src),
        "clone_from must copy the non-finite latch"
    );
    assert_eq!(
        dst.unknown_key_latch(),
        src.unknown_key_latch(),
        "clone_from must copy the unknown-key latch"
    );
}

#[test]
fn clone_from_with_a_shared_schema_allocates_nothing() {
    // `src.clone()` shares the schema `Arc`, so the fast path overwrites the
    // f64 slots in place.
    let src = telemetry_with_keys(&["power_kw", "soc", "reactive_power_var"], 10.0);
    let mut dst = src.clone();
    dst.set("power_kw", 0.0);
    assert_eq!(
        allocations_of_clone_from(&mut dst, &src),
        0,
        "clone_from between maps sharing a schema must not allocate"
    );
    assert_eq!(dst, src, "a shared-schema clone_from must copy every value");
}

#[test]
fn clone_from_with_a_distinct_schema_reuses_value_capacity() {
    // Two independently built maps hold distinct schema `Arc`s but the same
    // keys, so the fallback adopts the source's schema and copies the values
    // into the destination's already-sufficient capacity.
    let keys = ["power_kw", "soc", "reactive_power_var"];
    let src = telemetry_with_keys(&keys, 10.0);
    let mut dst = telemetry_with_keys(&keys, 0.0);
    assert_eq!(
        allocations_of_clone_from(&mut dst, &src),
        0,
        "clone_from with a sufficient value capacity must not allocate"
    );
    assert_eq!(dst, src, "the adopted-schema path must copy every value");

    // A shorter destination grows through the fallback and still equals the
    // source.
    let mut short = telemetry_with_keys(&["power_kw"], 0.0);
    short.clone_from(&src);
    assert_eq!(short, src);
}

#[test]
fn clone_from_clears_a_destination_latch_on_both_paths() {
    // A clean source clears both latches of a latched destination, on the
    // shared-schema fast path and the distinct-schema fallback.
    let clean = telemetry_with_keys(&["power_kw"], 1.0);
    let mut fast_dst = clean.clone();
    fast_dst.insert("power_kw", f64::NAN);
    fast_dst.set("unregistered", 1.0);
    assert!(fast_dst.non_finite_latch().is_some());
    assert!(fast_dst.unknown_key_latch().is_some());
    assert_eq!(allocations_of_clone_from(&mut fast_dst, &clean), 0);
    assert_eq!(fast_dst, clean);
    assert!(fast_dst.non_finite_latch().is_none());
    assert!(fast_dst.unknown_key_latch().is_none());

    let mut slow_dst = telemetry_latched_non_finite("power_kw");
    slow_dst.set("unregistered", 1.0);
    let clean_other = telemetry_with_keys(&["power_kw"], 10.0);
    assert_eq!(allocations_of_clone_from(&mut slow_dst, &clean_other), 0);
    assert_eq!(slow_dst, clean_other);
    assert!(slow_dst.non_finite_latch().is_none());
    assert!(slow_dst.unknown_key_latch().is_none());
}

#[test]
fn clone_from_copies_a_source_latch_on_both_paths() {
    // A latched source yields a latched copy, on the shared-schema fast path
    // and the distinct-schema fallback.
    let shared_src = telemetry_latched_non_finite("power_kw");
    let mut shared_dst = shared_src.clone();
    shared_dst.set("power_kw", 0.0);
    shared_dst.clone_from(&shared_src);
    assert_latches_match(&shared_dst, &shared_src);

    let mut fallback_dst = telemetry_with_keys(&["other_key"], 0.0);
    let fallback_src = telemetry_latched_non_finite("power_kw");
    fallback_dst.clone_from(&fallback_src);
    assert_latches_match(&fallback_dst, &fallback_src);

    // The unknown-key latch, on both paths.
    let unknown_src = telemetry_latched_unknown_key("unregistered");
    let mut unknown_shared = unknown_src.clone();
    unknown_shared.clone_from(&unknown_src);
    assert_latches_match(&unknown_shared, &unknown_src);
    let mut unknown_fallback = telemetry_with_keys(&["other_key"], 0.0);
    unknown_fallback.clone_from(&unknown_src);
    assert_latches_match(&unknown_fallback, &unknown_src);
}

#[test]
fn clone_from_of_a_sealed_map_allocates_nothing() {
    // The seal is a shared `Arc<HashSet>`: cloning it across the pointer
    // copy is a refcount bump, never a heap allocation.
    let fields = [
        TelemetryField::power_kw("charge_kw", "charging power"),
        TelemetryField::ratio("soc", "state of charge"),
    ];
    let src = Telemetry::from_fields(&fields);
    let mut dst = src.clone();
    dst.set("charge_kw", 9.0);
    assert_eq!(
        allocations_of_clone_from(&mut dst, &src),
        0,
        "clone_from of a sealed map must not allocate"
    );
    assert_eq!(dst, src);
    assert!(dst.is_sealed());

    // Two independently built sealed maps share the declaration set's
    // contents but not its `Arc`; the seal still copies without allocating.
    let other = Telemetry::from_fields(&fields);
    assert_eq!(allocations_of_clone_from(&mut dst, &other), 0);
    assert_eq!(dst, other);
}

#[test]
fn domain_update_clone_from_reuses_allocations() {
    // Capacities suffice (same shapes): both vectors are reused in place
    // and nothing allocates.
    let mut dst = DomainUpdate {
        domain_id: DomainId(7),
        zone_temperatures_c: vec![(ZoneId(1), 20.0), (ZoneId(2), 21.0)],
        custom_payload: Some(vec![0.0; 5]),
        interzone_exchanges: Vec::new(),
    };
    let src = DomainUpdate {
        domain_id: DomainId(7),
        zone_temperatures_c: vec![(ZoneId(1), 25.0), (ZoneId(2), 26.0)],
        custom_payload: Some(vec![1.0; 5]),
        interzone_exchanges: Vec::new(),
    };
    black_box(&dst);
    let before = thread_allocations().expect("the test installs the counting allocator");
    dst.clone_from(&src);
    let after = thread_allocations().expect("the test installs the counting allocator");
    assert_eq!(
        after - before,
        0,
        "clone_from with sufficient capacities must not allocate"
    );
    assert_eq!(dst, src);

    // A shorter destination grows through the fallback and still equals
    // the source.
    let mut short = DomainUpdate {
        domain_id: DomainId(7),
        zone_temperatures_c: vec![(ZoneId(1), 20.0)],
        custom_payload: None,
        interzone_exchanges: Vec::new(),
    };
    short.clone_from(&src);
    assert_eq!(short, src);
}

#[test]
fn domain_update_clone_from_reuses_the_interzone_exchange_buffer() {
    let exchange = |sensible_w| InterzoneExchange {
        connection_id: "living-door".to_string(),
        from_zone: ZoneId(1),
        to_zone: ZoneId(2),
        open_fraction: 1.0,
        volume_flow_m3_s: 0.3,
        mass_flow_kg_s: 0.36,
        sensible_w,
        moisture_mass_flow_kg_s: Some(0.0001),
    };
    let src = DomainUpdate {
        domain_id: THERMAL,
        zone_temperatures_c: vec![(ZoneId(1), 25.0), (ZoneId(2), 26.0)],
        custom_payload: None,
        interzone_exchanges: vec![exchange(50.0), exchange(60.0)],
    };
    let mut dst = DomainUpdate {
        domain_id: THERMAL,
        zone_temperatures_c: vec![(ZoneId(1), 20.0), (ZoneId(2), 21.0)],
        custom_payload: None,
        interzone_exchanges: vec![exchange(0.0), exchange(0.0)],
    };
    let buffer = dst.interzone_exchanges.as_ptr();
    let capacity = dst.interzone_exchanges.capacity();
    black_box(&dst);
    dst.clone_from(&src);
    assert_eq!(
        dst.interzone_exchanges.as_ptr(),
        buffer,
        "clone_from must copy exchanges into the existing buffer"
    );
    assert_eq!(dst.interzone_exchanges.capacity(), capacity);
    assert_eq!(dst, src);
}
