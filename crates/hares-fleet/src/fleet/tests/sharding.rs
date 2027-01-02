//! Behavioral tests for balanced fleet shard planning and `Fleet::shard`.

use super::*;
use crate::FleetShardPlan;

#[test]
fn contiguous_plan_balances_ranges_and_tiles_every_home_once() {
    let plan = FleetShardPlan::contiguous(5, 2).expect("5 homes over 2 shards");
    assert_eq!(plan.home_count(), 5);
    assert_eq!(plan.shard_count(), 2);
    let ranges: Vec<(usize, std::ops::Range<usize>)> = plan
        .ranges()
        .iter()
        .map(|spec| {
            assert_eq!(spec.shard_count(), 2);
            (spec.shard_index(), spec.home_range().clone())
        })
        .collect();
    assert_eq!(ranges, vec![(0, 0..3), (1, 3..5)]);
    for home in 0..5 {
        let spec = plan.shard_of(home).expect("every covered home has a shard");
        assert!(spec.home_range().contains(&home));
        assert_eq!(
            spec.shard_index(),
            ranges
                .iter()
                .find(|(_, range)| range.contains(&home))
                .expect("the home is covered")
                .0
        );
    }
    assert!(plan.shard_of(5).is_none());

    let uneven = FleetShardPlan::contiguous(5, 3).expect("5 homes over 3 shards");
    let ranges: Vec<std::ops::Range<usize>> = uneven
        .ranges()
        .iter()
        .map(|spec| spec.home_range().clone())
        .collect();
    assert_eq!(ranges, vec![0..2, 2..4, 4..5]);

    let one_each = FleetShardPlan::contiguous(3, 3).expect("3 homes over 3 shards");
    assert_eq!(one_each.ranges().len(), 3);
    assert!(
        one_each
            .ranges()
            .iter()
            .all(|spec| spec.home_range().len() == 1)
    );
}

#[test]
fn contiguous_plan_rejects_zero_homes_zero_shards_and_more_shards_than_homes() {
    for (homes, shards) in [(0, 1), (3, 0), (0, 0), (2, 3)] {
        match FleetShardPlan::contiguous(homes, shards) {
            Err(FleetError::InvalidShardPlan { message }) => {
                assert!(!message.is_empty(), "the refusal names the constraint");
            }
            Ok(_) => panic!("plan({homes}, {shards}) must be rejected"),
            Err(other) => panic!("expected InvalidShardPlan, got {other:?}"),
        }
    }
}

#[test]
fn fleet_shard_slices_entries_and_preserves_alignment_and_progress() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let completed = Arc::new(AtomicUsize::new(0));
    let callback_completed = Arc::clone(&completed);
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 4))
        .expect("fleet construction")
        .with_alignment(Alignment::Instant(
            FixedOffset::east_opt(0).expect("a zero offset is representable"),
        ))
        .with_progress(move |_done, _total| {
            callback_completed.fetch_add(1, Ordering::Relaxed);
        });
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    let spec = &plan.ranges()[1];
    let shard = fleet.shard(spec).expect("the shard slices the fleet");
    assert_eq!(shard.len(), 2);
    assert_eq!(shard.bldg_ids(), vec![3, 4]);

    let result = shard
        .simulate(&test_report(), 1, chunk(64))
        .expect("the shard runs");
    assert_eq!(result.homes.len(), 2);
    assert_eq!(
        completed.load(Ordering::Relaxed),
        2,
        "the shard preserves the progress callback"
    );
    assert_eq!(
        result
            .aggregate
            .schema()
            .metadata()
            .get("hares:utc_offset_s"),
        Some(&"0".to_string()),
        "the shard preserves the declared Instant alignment instead of falling back to \
         the home's site offset"
    );
}

#[test]
fn fleet_shard_rejects_a_range_outside_the_fleet() {
    let dir = tempdir().expect("temp dir");
    let fleet = Fleet::from_buildings(short_configs(dir.path(), 2)).expect("fleet construction");
    let plan = FleetShardPlan::contiguous(4, 2).expect("plan");
    let spec = &plan.ranges()[1];
    match fleet.shard(spec) {
        Err(FleetError::InvalidShardPlan { .. }) => {}
        Ok(_) => panic!("a range past the fleet entries must fail"),
        Err(other) => panic!("expected InvalidShardPlan, got {other:?}"),
    }
}

#[test]
fn fleet_shard_clears_the_full_fleet_resstock_build_report() {
    let _parse_count_exclusive = PARSE_COUNT_EXCLUSIVITY
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let tmp = tempdir().expect("tmp");
    let pq = tmp.path().join("test.parquet");
    write_resstock_parquet_v2025(&pq, 176_227);
    let fixtures = resstock_fixtures_root().join("2025.1");
    let fleet = Fleet::from_resstock(
        &pq,
        &fixtures,
        &fixtures.join("weather"),
        Some(ResStockVersion::V2025_1),
        None,
        None,
        None,
        &repo_defaults_path(),
        None,
        None,
    )
    .expect("fleet construction");
    assert_eq!(fleet.len(), 1);
    assert!(
        fleet.build_report().is_some(),
        "the full ResStock fleet carries its construction report"
    );
    let plan = FleetShardPlan::contiguous(1, 1).expect("plan");
    let shard = fleet.shard(&plan.ranges()[0]).expect("shard");
    assert!(
        shard.build_report().is_none(),
        "a shard must not misattribute the full-fleet construction report"
    );
    assert_eq!(shard.bldg_ids(), fleet.bldg_ids());
}
