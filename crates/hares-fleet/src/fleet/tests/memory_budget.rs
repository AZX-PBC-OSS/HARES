//! Behavioral tests for the resident `SteppableFleet` memory budget,
//! accounted usage, build-wave admission, and cross-Rust/Python refusal
//! contract.

use super::*;
use crate::memory::{DEFAULT_PER_DWELLING_CHARGE_BYTES, MemoryBudget, MemoryComponent};
use crate::{FleetMemoryUsage, SteppableFleetOptions};

fn memory_report_configs(dir: &Path, count: usize) -> Vec<DwellingConfig> {
    let mut configs = build_valid_configs(dir, count);
    for config in &mut configs {
        for report in &mut config.settings.sim_config.reports {
            report.destination = hares_input::Destination::Memory;
        }
    }
    configs
}

fn budget_with(max_bytes: u64, per_dwelling_bytes: u64) -> MemoryBudget {
    MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(max_bytes).expect("nonzero max"),
        std::num::NonZeroU64::new(per_dwelling_bytes).expect("nonzero charge"),
    )
}

fn options_with_budget(n_threads: usize, budget: MemoryBudget) -> SteppableFleetOptions {
    SteppableFleetOptions::new()
        .with_threads(n_threads)
        .with_memory_budget(budget)
}

fn expect_exceeded<T: std::fmt::Debug>(result: crate::fleet::Result<T>) -> FleetError {
    match result {
        Err(err @ FleetError::MemoryBudgetExceeded { .. }) => err,
        other => panic!("expected MemoryBudgetExceeded, got {other:?}"),
    }
}

#[test]
fn memory_usage_reports_resident_accounted_components_and_identity() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 2);
    let (fleet, errors) = SteppableFleet::from_configs(configs, 0).expect("fleet builds");
    assert!(errors.is_empty());

    let usage: FleetMemoryUsage = fleet.memory_usage();
    assert_eq!(usage.homes, 2);
    assert_eq!(usage.live_home_count, 2);
    assert_eq!(
        usage.per_dwelling_charge_bytes,
        DEFAULT_PER_DWELLING_CHARGE_BYTES
    );
    assert_eq!(usage.live_home_bytes, 2 * DEFAULT_PER_DWELLING_CHARGE_BYTES);
    assert!(usage.shared_input_bytes > 0, "shared inputs are accounted");
    assert!(
        usage.result_bytes > 0,
        "memory report projection is counted"
    );
    assert_eq!(usage.fold_bytes, 0);
    assert_eq!(usage.checkpoint_bytes, 0);
    assert_eq!(usage.fixed_reserve_bytes, 0);
    assert_eq!(usage.budget_bytes, None);
    assert!(!usage.has_unestimated_shared);
    assert_eq!(
        usage.accounted_bytes,
        usage
            .shared_input_bytes
            .saturating_add(usage.live_home_bytes)
            .saturating_add(usage.result_bytes)
    );
    assert!(
        usage.process_memory.source == "linux-proc-status"
            || usage.process_memory.source == "unavailable"
    );
}

#[test]
fn memory_usage_dedupes_shared_arc_owners_by_pointer_identity() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let one = memory_report_configs(dir.path(), 1);
    let (fleet_one, _) = SteppableFleet::from_configs(one.clone(), 0).expect("one home");
    let one_usage = fleet_one.memory_usage();

    let two = memory_report_configs(dir.path(), 2);
    let (fleet_two, _) = SteppableFleet::from_configs(two.clone(), 0).expect("two homes");
    let two_usage = fleet_two.memory_usage();

    // The shared HPXML, weather, schedule, and defaults handles are counted
    // once for both homes; only the per-blueprint derived data grows.
    assert!(
        two_usage.shared_input_bytes > one_usage.shared_input_bytes,
        "the second blueprint still owns its derived resampled schedule"
    );
    assert!(
        two_usage.shared_input_bytes < one_usage.shared_input_bytes * 2,
        "shared Arc owners must not be counted once per home: one={} two={}",
        one_usage.shared_input_bytes,
        two_usage.shared_input_bytes
    );
}

fn assert_blueprint_shared_owners_are_not_recounted(fleet: &SteppableFleet) {
    let blueprint = fleet.dwellings[0].blueprint();
    let inputs = blueprint.inputs();
    let source_bytes = inputs
        .weather
        .series()
        .expect("file weather")
        .estimated_retained_memory_bytes();
    let grid_bytes = blueprint
        .resampled_weather()
        .expect("resampled weather")
        .estimated_memory_bytes();
    assert!(
        inputs.weather.estimated_memory_bytes() >= source_bytes + grid_bytes,
        "the parsed-weather estimate includes its cached source and resampled grid"
    );

    let mut already_counted = inputs.estimated_memory_bytes();
    already_counted =
        already_counted.saturating_add(blueprint.resampled_schedule().estimated_memory_bytes());
    if let Some(records) = blueprint.input_records() {
        already_counted = already_counted.saturating_add(records.estimated_memory_bytes());
    }
    let shared_input_bytes = fleet.memory_usage().shared_input_bytes;
    assert!(
        shared_input_bytes <= already_counted as u64,
        "blueprint shared owners must not be charged twice: usage={shared_input_bytes}, already_counted={already_counted}"
    );
    let has_lazy_forcing = fleet.dwellings[0].environment.forcing_blocks().is_some();
    let duplicate_bytes = if has_lazy_forcing {
        source_bytes.saturating_add(grid_bytes)
    } else {
        source_bytes
    };
    assert!(
        shared_input_bytes.saturating_add(duplicate_bytes as u64) <= already_counted as u64,
        "cached weather owners must not charge the parent source or pinned grid again: \
         usage={shared_input_bytes}, duplicate={duplicate_bytes}, \
         already_counted={already_counted}, lazy_forcing={has_lazy_forcing}"
    );
}

#[test]
fn memory_usage_charges_shared_source_content_once_across_provenance_clones() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let prepare = |config: DwellingConfig| {
        let inputs = hares_input::ParsedInputs::parse(
            &config.hpxml,
            config.schedule.as_ref(),
            &config.weather,
            &config.defaults,
            None,
        )
        .expect("inputs parse");
        PreparedDwelling {
            inputs,
            settings: config.settings,
        }
    };
    let assert_source_charged_once =
        |path: DwellingConfig, text: DwellingConfig, source_len: usize, label: &str| {
            let (path_fleet, _) =
                SteppableFleet::from_parsed_inputs(vec![prepare(path)], 0).expect("path fleet");
            let path_bytes = path_fleet.memory_usage().shared_input_bytes;
            let (text_fleet, _) =
                SteppableFleet::from_parsed_inputs(vec![prepare(text)], 0).expect("text fleet");
            let text_bytes = text_fleet.memory_usage().shared_input_bytes;
            let added = text_bytes
                .checked_sub(path_bytes)
                .expect("shared text content adds retained bytes");
            assert!(
                added < 2 * source_len as u64,
                "one shared {label} allocation must not be charged per provenance clone: \
             path={path_bytes}, text={text_bytes}, added={added}, source_len={source_len}"
            );
        };

    let hpxml = fs::read_to_string(fixture_hpxml_path()).expect("HPXML source");
    let mut text = memory_report_configs(dir.path(), 1).remove(0);
    text.hpxml = InputSource::Text(hpxml.clone().into());
    assert_source_charged_once(
        memory_report_configs(dir.path(), 1).remove(0),
        text,
        hpxml.len(),
        "HPXML",
    );

    let weather = build_epw_8760();
    let mut text = memory_report_configs(dir.path(), 1).remove(0);
    text.weather = WeatherInput::Text {
        content: weather.clone().into(),
        format: hares_input::WeatherFormat::Epw,
    };
    assert_source_charged_once(
        memory_report_configs(dir.path(), 1).remove(0),
        text,
        weather.len(),
        "weather",
    );
}

#[test]
fn memory_usage_accounts_for_forcing_tables_after_cache_eviction() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");

    let (homogeneous, errors) =
        SteppableFleet::from_configs(memory_report_configs(dir.path(), 5), 0)
            .expect("homogeneous fleet builds");
    assert!(errors.is_empty());
    let homogeneous_bytes = homogeneous.memory_usage().shared_input_bytes;
    let table_bytes = homogeneous.dwellings[0]
        .environment
        .forcing_table()
        .expect("the fixture builds an eager forcing table")
        .estimated_memory_bytes() as u64;

    let mut heterogeneous = memory_report_configs(dir.path(), 5);
    for (index, config) in heterogeneous.iter_mut().enumerate() {
        config.settings.sim_config.site_location.latitude_deg = Some(39.0 + index as f64);
    }
    let (heterogeneous, errors) =
        SteppableFleet::from_configs(heterogeneous, 0).expect("heterogeneous fleet builds");
    assert!(errors.is_empty());
    let heterogeneous_bytes = heterogeneous.memory_usage().shared_input_bytes;

    // One weather handle retains only four forcing tables strongly. The fifth
    // remains alive in its dwelling and must still be charged exactly once.
    let additional = heterogeneous_bytes
        .checked_sub(homogeneous_bytes)
        .expect("distinct forcing grids add shared memory");
    assert!(
        additional >= 4 * table_bytes,
        "all four additional live tables must be charged, not only the three additional cached tables: additional={additional}, one_table={table_bytes}"
    );
}

#[test]
fn memory_usage_does_not_recount_blueprint_shared_owners() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 1);
    let (fleet, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("one home");
    assert_blueprint_shared_owners_are_not_recounted(&fleet);

    let mut with_manifest = configs;
    with_manifest[0].zone_manifest = Some(InputSource::Text(
        r#"schema_version = 1

[[zones]]
key = "Indoor"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 250.838208
volume_m3 = 611.6438863872
"#
        .into(),
    ));
    let (fleet, errors) = SteppableFleet::from_configs(with_manifest, 0).expect("manifest home");
    assert!(errors.is_empty(), "manifest home builds: {errors:?}");
    assert_blueprint_shared_owners_are_not_recounted(&fleet);
}

#[test]
fn memory_usage_dedupes_eager_materialized_weather_with_blueprint() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 1);
    configs[0].settings.sim_config.time_res = Duration::hours(1);
    let prepared: Vec<PreparedDwelling> = configs
        .iter()
        .map(|config| {
            let inputs = hares_input::ParsedInputs::parse(
                &config.hpxml,
                config.schedule.as_ref(),
                &config.weather,
                &config.defaults,
                None,
            )
            .expect("inputs parse");
            let eager = inputs
                .weather
                .resampled(
                    3600,
                    config.settings.sim_config.first_hour_interpolation,
                    config.settings.sim_config.start_time.naive_local(),
                    config.settings.sim_config.weather_year,
                )
                .expect("same-step weather materializes eagerly");
            assert!(Arc::ptr_eq(
                &eager,
                &inputs.weather.series().expect("file weather")
            ));
            PreparedDwelling {
                inputs,
                settings: config.settings.clone(),
            }
        })
        .collect();
    let (fleet, errors) =
        SteppableFleet::from_parsed_inputs(prepared, 0).expect("fleet builds from parsed inputs");
    assert!(errors.is_empty());

    assert_blueprint_shared_owners_are_not_recounted(&fleet);
}

#[test]
fn memory_usage_does_not_recount_weather_pinned_by_lazy_forcing() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 1);
    configs[0].settings.sim_config.duration = Duration::days(365);
    configs[0].settings.sim_config.time_res = Duration::seconds(30);
    let (fleet, errors) = SteppableFleet::from_configs(configs, 0).expect("annual fleet builds");
    assert!(errors.is_empty());
    assert!(
        fleet.dwellings[0].environment.forcing_blocks().is_some(),
        "the annual sub-hourly horizon uses lazy forcing blocks"
    );

    assert_blueprint_shared_owners_are_not_recounted(&fleet);
}

#[test]
fn pre_io_admission_refuses_oversized_rosters_at_every_home_boundary() {
    let _exclusive = exclusive();
    let configs = build_missing_configs(4);
    let charge = 1_000u64;

    // A budget below one home refuses at index 0 before opening any missing
    // input path.
    let too_small = budget_with(1, charge);
    let err = expect_exceeded(SteppableFleet::from_configs_with_options(
        configs[..1].to_vec(),
        options_with_budget(2, too_small),
    ));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            bldg_id,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::LiveHomes);
            assert_eq!(home_index, Some(0));
            assert_eq!(bldg_id, Some(1));
            assert_eq!(homes_admitted, 0);
        }
        other => panic!("unexpected error: {other}"),
    }

    for allowed in 1..=3usize {
        let budget = budget_with((allowed as u64) * charge, charge);
        // Exactly the admitted roster passes pre-I/O admission and reaches
        // the missing-path build failures.
        match SteppableFleet::from_configs_with_options(
            configs[..allowed].to_vec(),
            options_with_budget(2, budget),
        ) {
            Err(FleetError::AllSteppableDwellingsFailed { count, .. }) => {
                assert_eq!(count, allowed);
            }
            other => panic!("expected all failed for allowed={allowed}, got {other:?}"),
        }
        // One more requested home refuses before the missing-path I/O error.
        let err = match SteppableFleet::from_configs_with_options(
            configs[..allowed + 1].to_vec(),
            options_with_budget(2, budget),
        ) {
            Err(err @ FleetError::MemoryBudgetExceeded { .. }) => err,
            other => panic!("expected budget refusal for allowed={allowed}, got {other:?}"),
        };
        match err {
            FleetError::MemoryBudgetExceeded {
                home_index,
                homes_admitted,
                bldg_id,
                attempted_bytes,
                ..
            } => {
                assert_eq!(home_index, Some(allowed));
                assert_eq!(bldg_id, Some(allowed as i64 + 1));
                assert_eq!(homes_admitted, allowed);
                assert_eq!(attempted_bytes, (allowed as u64 + 1) * charge);
            }
            other => panic!("unexpected error: {other}"),
        }
    }
}

#[test]
fn pre_io_admission_refuses_unestimated_shared_even_with_a_reserve() {
    use crate::memory::SharedInputAccounting;

    let mut shared = SharedInputAccounting::default();
    shared.add_estimate(usize::MAX);
    assert!(shared.has_unestimated());
    let max = u64::MAX;
    let reserve = 16_777_216;
    let budget = MemoryBudget::new_with_charge(
        std::num::NonZeroU64::new(max).expect("nonzero max"),
        std::num::NonZeroU64::new(1_000).expect("nonzero charge"),
    )
    .with_fixed_reserve(reserve);
    let err = match super::super::steppable::admit_roster_before_io(budget, 1, |_| 7, &shared) {
        Err(err) => err,
        Ok(()) => panic!("unestimated shared inputs must always refuse"),
    };
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            budget_bytes,
            fixed_reserve_bytes,
            attempted_bytes,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            assert_eq!(budget_bytes, max);
            assert_eq!(fixed_reserve_bytes, reserve);
            assert_eq!(attempted_bytes, u64::MAX);
            assert_eq!(homes_admitted, 0);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn from_parsed_inputs_pre_io_uses_the_exact_known_shared_handles() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 1);
    let prepared: Vec<PreparedDwelling> = configs
        .iter()
        .map(|config| {
            let inputs = hares_input::ParsedInputs::parse(
                &config.hpxml,
                config.schedule.as_ref(),
                &config.weather,
                &config.defaults,
                None,
            )
            .expect("prepared inputs parse");
            PreparedDwelling {
                inputs,
                settings: config.settings.clone(),
            }
        })
        .collect();
    let charge = 1_000u64;
    let budget = budget_with(charge, charge);
    let err = expect_exceeded(SteppableFleet::from_parsed_inputs_with_options(
        prepared,
        options_with_budget(2, budget),
    ));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            bldg_id,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            assert_eq!(home_index, Some(0));
            assert_eq!(bldg_id, Some(1));
            assert_eq!(homes_admitted, 0);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn try_from_prepared_with_options_keeps_prepare_all_then_profile_check_before_build() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 2);
    let mut items = configs;
    items[1].settings.sim_config.physics_profile = hares_input::PhysicsProfile::Fast;
    let prepared_count = AtomicUsize::new(0);
    let budget = budget_with(
        100 * DEFAULT_PER_DWELLING_CHARGE_BYTES,
        DEFAULT_PER_DWELLING_CHARGE_BYTES,
    );
    let err = SteppableFleet::try_from_prepared_with_options(
        &items,
        options_with_budget(2, budget),
        |config| config.settings.bldg_id,
        |config| {
            prepared_count.fetch_add(1, Ordering::SeqCst);
            let inputs = hares_input::ParsedInputs::parse(
                &config.hpxml,
                config.schedule.as_ref(),
                &config.weather,
                &config.defaults,
                None,
            )?;
            Ok(PreparedDwelling {
                inputs,
                settings: config.settings.clone(),
            })
        },
    )
    .expect_err("mixed profiles refuse before building");
    assert_eq!(
        prepared_count.load(Ordering::SeqCst),
        2,
        "every entry prepares before the profile check"
    );
    assert!(matches!(
        err,
        FleetError::HeterogeneousPhysicsProfiles {
            first_index: 0,
            second_index: 1,
            ..
        }
    ));
}

#[test]
fn pre_io_admission_refuses_before_prepare_runs_or_a_pool_is_built() {
    let _exclusive = exclusive();
    let items = vec![1_i64, 2];
    let budget = budget_with(1_000, 1_000);
    let prepared = std::sync::atomic::AtomicUsize::new(0);
    let err = expect_exceeded(SteppableFleet::try_from_prepared_with_options(
        &items,
        options_with_budget(2, budget),
        |item| *item,
        |_item| {
            prepared.fetch_add(1, Ordering::SeqCst);
            panic!("prepare must not run for an over-budget roster")
        },
    ));
    assert_eq!(prepared.load(Ordering::SeqCst), 0);
    match err {
        FleetError::MemoryBudgetExceeded {
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(home_index, Some(1));
            assert_eq!(homes_admitted, 1);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn requested_homes_are_admitted_before_the_timing_filter() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 2);
    // The second home would be removed by the timing filter (different
    // duration), but the requested roster is still counted by admission.
    configs[1].settings.sim_config.duration = chrono::Duration::hours(2);
    let budget = budget_with(2_000, 2_000);
    let err = expect_exceeded(SteppableFleet::from_configs_with_options(
        configs,
        options_with_budget(0, budget),
    ));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::LiveHomes);
            assert_eq!(home_index, Some(1));
            assert_eq!(homes_admitted, 1);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn post_wave_shared_refusal_drops_all_built_homes_and_reports_shared_component() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 1);
    let (one_fleet, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("one home");
    let fitted = one_fleet.memory_usage().accounted_bytes;

    // Two homes with different weather handles: the first home fits exactly
    // at fitted + 1, and the second home's new shared weather handle pushes
    // the shared component over before its live charge is considered.
    let mut two = memory_report_configs(dir.path(), 2);
    let weather2 = dir.path().join("weather-2.epw");
    fs::copy(dir.path().join("weather.epw"), &weather2).expect("copy weather");
    two[1].weather = WeatherInput::Path(weather2);
    let budget = budget_with(fitted + 1, DEFAULT_PER_DWELLING_CHARGE_BYTES);
    let err = expect_exceeded(SteppableFleet::from_configs_with_options(
        two,
        options_with_budget(0, budget),
    ));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            bldg_id,
            homes_admitted,
            attempted_bytes,
            budget_bytes,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            assert_eq!(home_index, Some(1));
            assert_eq!(bldg_id, Some(2));
            assert_eq!(homes_admitted, 1);
            assert_eq!(budget_bytes, fitted + 1);
            assert!(attempted_bytes > budget_bytes);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn failed_resident_builds_still_charge_cached_shared_inputs() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 2);
    let (one_fleet, _) = SteppableFleet::from_configs(configs[..1].to_vec(), 0)
        .expect("the successful reference home builds");
    let budget = budget_with(
        one_fleet.memory_usage().accounted_bytes,
        DEFAULT_PER_DWELLING_CHARGE_BYTES,
    );

    // This home caches distinct weather, defaults, HPXML and schedule handles
    // before its invalid manifest fails the build. Those cached allocations
    // remain alive beside the already-admitted home for the rest of construction.
    let weather = dir.path().join("weather-failed.epw");
    fs::copy(dir.path().join("weather.epw"), &weather).expect("copy weather");
    configs[1].weather = WeatherInput::Path(weather);
    configs[1].zone_manifest = Some(InputSource::Text("not a zone manifest".into()));

    let err = expect_exceeded(SteppableFleet::from_configs_with_options(
        configs,
        options_with_budget(0, budget),
    ));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            assert_eq!(home_index, Some(1));
            assert_eq!(homes_admitted, 1);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn post_wave_recorder_refusal_reports_results_and_drops_the_fleet() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 1);
    let (fleet, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("one home");
    let usage = fleet.memory_usage();
    assert!(usage.result_bytes > 0);
    // Below shared + recorder projection, so the Results stage refuses before
    // the live-home charge would be added; pre-I/O admission still accepts
    // the one-home roster at the default charge.
    let budget = budget_with(
        usage.shared_input_bytes + usage.result_bytes - 1,
        DEFAULT_PER_DWELLING_CHARGE_BYTES,
    );
    let err = expect_exceeded(SteppableFleet::from_configs_with_options(
        configs,
        options_with_budget(0, budget),
    ));
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            bldg_id,
            homes_admitted,
            detail,
            ..
        } => {
            assert_eq!(component, MemoryComponent::Results);
            assert_eq!(home_index, Some(0));
            assert_eq!(bldg_id, Some(1));
            assert_eq!(homes_admitted, 0);
            assert!(detail.contains("max_memory_rows"), "detail: {detail}");
            assert!(
                detail.contains("callback") || detail.contains("Parquet"),
                "detail: {detail}"
            );
            assert!(detail.contains("raise the memory budget"), "{detail}");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn recorder_projection_covers_the_preallocated_chunk_buffers() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 1);
    configs[0].settings.sim_config.output_chunk_size = 4_096;
    let (fleet, errors) = SteppableFleet::from_configs(configs, 0).expect("fleet builds");
    assert!(errors.is_empty());

    let dwelling = &fleet.dwellings[0];
    let recorder = &dwelling.recorders[0];
    let rows = dwelling.sim_config().timestep_count() as u64;
    let chunk_rows = recorder.chunk_size() as u64;
    let width = crate::memory::conservative_row_width(recorder.schema()).expect("fixed schema");
    let projected = crate::memory::projected_recorder_bytes(dwelling).expect("projection");
    assert!(
        projected >= (rows + chunk_rows) * width,
        "the full run plus one preallocated chunk must fit: rows={rows}, chunk_rows={chunk_rows}, width={width}, projected={projected}"
    );
}

#[test]
fn all_steppable_dwellings_failed_precedes_post_build_accounting() {
    let _exclusive = exclusive();
    let configs = build_missing_configs(1);
    let budget = budget_with(
        DEFAULT_PER_DWELLING_CHARGE_BYTES,
        DEFAULT_PER_DWELLING_CHARGE_BYTES,
    );
    match SteppableFleet::from_configs_with_options(configs, options_with_budget(0, budget)) {
        Err(FleetError::AllSteppableDwellingsFailed { count, .. }) => assert_eq!(count, 1),
        other => panic!("expected AllSteppableDwellingsFailed, got {other:?}"),
    }
}

#[test]
fn heterogeneous_profiles_precede_budgeted_wave_building() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 2);
    configs[1].settings.sim_config.physics_profile = hares_input::PhysicsProfile::Fast;
    let budget = budget_with(
        100 * DEFAULT_PER_DWELLING_CHARGE_BYTES,
        DEFAULT_PER_DWELLING_CHARGE_BYTES,
    );
    match SteppableFleet::from_configs_with_options(configs, options_with_budget(2, budget)) {
        Err(FleetError::HeterogeneousPhysicsProfiles {
            first_index,
            second_index,
            ..
        }) => {
            assert_eq!(first_index, 0);
            assert_eq!(second_index, 1);
        }
        other => panic!("expected HeterogeneousPhysicsProfiles, got {other:?}"),
    }
}

#[test]
fn fitting_budgeted_fleet_matches_unbudgeted_usage_and_steps_bitwise() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 2);
    let (mut unbudgeted, _) = SteppableFleet::from_configs(configs.clone(), 1).expect("unbudgeted");
    let generous = budget_with(1_000_000_000, DEFAULT_PER_DWELLING_CHARGE_BYTES);
    let (mut budgeted, _) =
        SteppableFleet::from_configs_with_options(configs, options_with_budget(1, generous))
            .expect("budgeted");

    let unbudgeted_usage = unbudgeted.memory_usage();
    let budgeted_usage = budgeted.memory_usage();
    assert_eq!(budgeted_usage.homes, unbudgeted_usage.homes);
    assert_eq!(
        budgeted_usage.shared_input_bytes,
        unbudgeted_usage.shared_input_bytes
    );
    assert_eq!(
        budgeted_usage.live_home_bytes,
        unbudgeted_usage.live_home_bytes
    );
    assert_eq!(budgeted_usage.result_bytes, unbudgeted_usage.result_bytes);
    assert_eq!(
        budgeted_usage.accounted_bytes,
        unbudgeted_usage.accounted_bytes
    );
    assert_eq!(budgeted_usage.budget_bytes, Some(1_000_000_000));
    assert_eq!(unbudgeted_usage.budget_bytes, None);

    for _ in 0..2 {
        assert_eq!(
            budgeted.step().expect("step"),
            unbudgeted.step().expect("step")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn repeated_budgeted_cycles_return_fd_and_thread_counts_to_baseline() {
    fn fd_count() -> usize {
        fs::read_dir("/proc/self/fd")
            .expect("proc fd directory")
            .count()
    }

    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 2);
    let fitted_usage = {
        let (fleet, _) = SteppableFleet::from_configs(configs.clone(), 0).expect("fleet");
        fleet.memory_usage()
    };
    let weather2 = dir.path().join("weather-hetero.epw");
    fs::copy(dir.path().join("weather.epw"), &weather2).expect("copy weather");
    let fitted = fitted_usage.accounted_bytes;
    let single_home_budget = {
        let (fleet, _) = SteppableFleet::from_configs(configs[..1].to_vec(), 0)
            .expect("single-home reference fleet");
        fleet.memory_usage().accounted_bytes
    };
    let generous = budget_with(1_000_000_000, DEFAULT_PER_DWELLING_CHARGE_BYTES);
    let small = budget_with(1, DEFAULT_PER_DWELLING_CHARGE_BYTES);

    let run_cycle = || {
        // Success construct/drop with a dedicated pool.
        let (mut fleet, _) = SteppableFleet::from_configs_with_options(
            configs.clone(),
            options_with_budget(2, generous),
        )
        .expect("budgeted fleet");
        // Snapshot/restore success cycle.
        fleet.step().expect("step");
        let state = fleet.snapshot_state(None).expect("snapshot");
        fleet.step().expect("step");
        fleet.restore_state(&state, None).expect("restore");
        drop(fleet);

        // Pre-I/O refusal with a dedicated thread count must not leave a pool.
        let _ = SteppableFleet::from_configs_with_options(
            configs.clone(),
            options_with_budget(2, small),
        )
        .expect_err("pre-I/O refusal");

        // Post-wave live-home refusal must drop built homes and the
        // dedicated pool.
        let _ = SteppableFleet::from_configs_with_options(
            configs.clone(),
            options_with_budget(
                2,
                budget_with(fitted - 1, DEFAULT_PER_DWELLING_CHARGE_BYTES),
            ),
        )
        .expect_err("post-wave live-home refusal");

        // Post-wave shared-input refusal with a dedicated pool: admit the
        // first home's cached inputs and recorder projection, but not the
        // second home's distinct weather handle.
        let mut hetero = memory_report_configs(dir.path(), 2);
        hetero[1].weather = WeatherInput::Path(dir.path().join("weather-hetero.epw"));
        match SteppableFleet::from_configs_with_options(
            hetero,
            options_with_budget(
                2,
                budget_with(
                    single_home_budget - DEFAULT_PER_DWELLING_CHARGE_BYTES + 1,
                    1,
                ),
            ),
        ) {
            Err(FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::SharedInputs,
                ..
            }) => {}
            other => panic!("expected shared refusal, got {other:?}"),
        }

        // Post-wave recorder refusal with a dedicated pool: a tiny live
        // charge lets the Results stage cross before the live-home charge.
        let recorder_budget = budget_with(
            fitted_usage.shared_input_bytes + fitted_usage.result_bytes - 1,
            1,
        );
        match SteppableFleet::from_configs_with_options(
            configs.clone(),
            options_with_budget(2, recorder_budget),
        ) {
            Err(FleetError::MemoryBudgetExceeded {
                component: MemoryComponent::Results,
                ..
            }) => {}
            other => panic!("expected results refusal, got {other:?}"),
        }

        // Snapshot-refusal cycle must leave no frame or pool behind.
        let tight = budget_with(fitted, DEFAULT_PER_DWELLING_CHARGE_BYTES);
        let (mut fleet, _) = SteppableFleet::from_configs_with_options(
            configs.clone(),
            options_with_budget(2, tight),
        )
        .expect("tight fleet");
        let _ = fleet.snapshot_state(None).expect_err("snapshot refusal");
        drop(fleet);
    };

    // Warm up every lazy process-global initialisation (including refusal
    // logging and parallel snapshot/restore) before taking the baseline so
    // one-time startup threads are not reported as a per-cycle leak.
    run_cycle();
    // Wait on Rayon's worker-exit signal rather than sampling `/proc` while
    // dedicated pools start or stop asynchronously.
    wait_for_dedicated_pool_workers(0);
    let baseline_fds = fd_count();

    for _ in 0..3 {
        run_cycle();
    }

    assert_eq!(
        fd_count(),
        baseline_fds,
        "file descriptors returned to baseline"
    );
    wait_for_dedicated_pool_workers(0);
}

fn prepare_home(config: &DwellingConfig) -> Result<PreparedDwelling, hares_types::HaresError> {
    let inputs = hares_input::ParsedInputs::parse(
        &config.hpxml,
        config.schedule.as_ref(),
        &config.weather,
        &config.defaults,
        None,
    )?;
    Ok(PreparedDwelling {
        inputs,
        settings: config.settings.clone(),
    })
}

#[test]
fn try_from_prepared_budget_accounts_all_prepared_shared_inputs_before_building() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 2);
    let options = |max_bytes: u64| {
        SteppableFleetOptions::new()
            .with_threads(0)
            .with_memory_budget(budget_with(max_bytes, DEFAULT_PER_DWELLING_CHARGE_BYTES))
    };
    let charge = DEFAULT_PER_DWELLING_CHARGE_BYTES;
    let over_budget = budget_with(2 * charge + 1, DEFAULT_PER_DWELLING_CHARGE_BYTES);
    let prepared: Vec<PreparedDwelling> = configs
        .iter()
        .map(|config| prepare_home(config).expect("prepared inputs parse"))
        .collect();
    let shared_prepared =
        match SteppableFleet::from_parsed_inputs_with_options(prepared, options(2 * charge + 1)) {
            Err(FleetError::MemoryBudgetExceeded {
                accounted_bytes,
                home_index,
                ..
            }) => {
                assert_eq!(home_index, Some(0));
                accounted_bytes
            }
            other => panic!("expected the from_parsed pre-I/O shared refusal, got {other:?}"),
        };
    let _ = over_budget;
    let tight = shared_prepared - 1;
    let err = SteppableFleet::try_from_prepared_with_options(
        &configs,
        options(tight),
        |config| config.settings.bldg_id,
        prepare_home,
    )
    .expect_err("the prepared shared inputs exceed the budget before any build");
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(
                (home_index, homes_admitted),
                (Some(0), 0),
                "the whole prepared roster is resident before the first build, so the first \
                 home must be refused (component={component}, shared_prepared={shared_prepared}, \
                 budget={tight})"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn try_from_prepared_budget_reconciles_failed_preparation_cache_and_zone_overlay_handles() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let configs = memory_report_configs(dir.path(), 2);
    let cache = hares_input::ParsedInputsCache::new();
    let manifest_text = r#"schema_version = 1

[[zones]]
key = "Indoor"
kind = "indoor"
conditioning = "conditioned"
floor_area_m2 = 250.838208
volume_m3 = 611.6438863872
"#;
    let manifest = hares_input::parse_zone_manifest_str(manifest_text, "the test zone manifest")
        .expect("valid zone manifest");
    let prepare = |config: &DwellingConfig| -> Result<PreparedDwelling, hares_types::HaresError> {
        let inputs = cache.parsed_inputs(
            &config.hpxml,
            config.schedule.as_ref(),
            &config.weather,
            &config.defaults,
            None,
        )?;
        let inputs = if config.settings.bldg_id == 1 {
            inputs.with_zone_manifest(&manifest)?
        } else {
            inputs
        };
        Ok(PreparedDwelling {
            inputs,
            settings: config.settings.clone(),
        })
    };
    let prepared: Vec<PreparedDwelling> = configs
        .iter()
        .map(|config| prepare(config).expect("cache-backed preparation succeeds"))
        .collect();
    let budget = budget_with(2, 1);
    let err = SteppableFleet::try_from_prepared_with_options_and_shared_cache(
        &configs,
        options_with_budget(0, budget),
        |config| config.settings.bldg_id,
        prepare,
        Some(&cache),
    )
    .expect_err("the retained original HPXML handle exceeds the budget before the first build");
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            assert_eq!((home_index, homes_admitted), (Some(0), 0));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    drop(prepared);
}

#[test]
fn try_from_prepared_budget_charges_handles_retained_by_failed_preparation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut configs = memory_report_configs(dir.path(), 2);
    let weather2 = dir.path().join("weather-failed-prep.epw");
    fs::copy(dir.path().join("weather.epw"), &weather2).expect("copy weather");
    configs[1].weather = WeatherInput::Path(weather2);
    let cache = hares_input::ParsedInputsCache::new();
    let failures = AtomicUsize::new(0);
    let err = SteppableFleet::try_from_prepared_with_options_and_shared_cache(
        &configs,
        options_with_budget(0, budget_with(2, 1)),
        |config| config.settings.bldg_id,
        |config| {
            let inputs = cache.parsed_inputs(
                &config.hpxml,
                config.schedule.as_ref(),
                &config.weather,
                &config.defaults,
                None,
            )?;
            if config.settings.bldg_id == 2 {
                failures.fetch_add(1, Ordering::SeqCst);
                return Err(hares_types::HaresError::Io(
                    "injected preparation failure".to_string(),
                ));
            }
            Ok(PreparedDwelling {
                inputs,
                settings: config.settings.clone(),
            })
        },
        Some(&cache),
    )
    .expect_err("failed preparation handles retained in the cache exceed the budget");
    assert_eq!(failures.load(Ordering::SeqCst), 1);
    match err {
        FleetError::MemoryBudgetExceeded {
            component,
            home_index,
            homes_admitted,
            ..
        } => {
            assert_eq!(component, MemoryComponent::SharedInputs);
            assert_eq!((home_index, homes_admitted), (Some(0), 0));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}
