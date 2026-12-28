//! Fleet weather stepping tests: one-shot `FleetWeather` arguments on the
//! steppable and batch paths, whole-fleet preflight atomicity, timestamp
//! helpers, and the external-weather refusal of `Fleet::simulate`.

use super::*;
use hares_input::{
    AnnualClimateSummary, Destination, ExternalWeatherConfig, FieldSource, SiteLocation,
    WeatherTick,
};

/// The Denver fixture's site location with an explicit standard-time UTC
/// offset, so a test can place otherwise identical premises on different
/// clocks.
fn external_site(utc_offset_h: f64) -> SiteLocation {
    let hpxml = fixture_hpxml_path();
    let building = hares_input::parse_hpxml(&hpxml).expect("the fixture HPXML parses");
    let weather = repo_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw");
    let meta = hares_input::read_weather_meta(&weather).expect("the fixture weather meta parses");
    let mut site = hares_input::resolve_site_location(
        &building.site,
        &meta,
        &hares_input::SiteLocationOverride::default(),
    );
    site.utc_offset_h = utc_offset_h;
    site.utc_offset_source = FieldSource::CallerOverride;
    site
}

/// A four-row schedule stamped at the premise's own local midnight and
/// offset, matching the fixture base home's event equipment columns.
fn schedule_csv_at_offset(utc_offset_h: f64) -> String {
    let offset = FixedOffset::east_opt((utc_offset_h * 3600.0) as i32).expect("valid offset");
    let start = offset
        .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
        .single()
        .expect("valid local start");
    let mut lines = vec![
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,hot_water_clothes_washer,hot_water_dishwasher"
            .to_string(),
    ];
    for (step, value) in [0.10, 0.20, 0.30, 0.40].into_iter().enumerate() {
        let timestamp = (start + Duration::minutes(15 * step as i64)).to_rfc3339();
        lines.push(format!(
            "{timestamp},1.0,{value},{value},{value},{value},{value},{value}"
        ));
    }
    lines.join("\n")
}

/// One sample home on file-free external weather at `utc_offset_h`'s local
/// 2021-01-01 midnight.
fn external_home_config(dir: &Path, bldg_id: i64, utc_offset_h: f64) -> DwellingConfig {
    let offset = FixedOffset::east_opt((utc_offset_h * 3600.0) as i32).expect("valid offset");
    let start = offset
        .with_ymd_and_hms(2021, 1, 1, 0, 0, 0)
        .single()
        .expect("valid local start");
    let schedule_path = dir.join(format!("schedule-{bldg_id}.csv"));
    write_temp_file(&schedule_path, &schedule_csv_at_offset(utc_offset_h));
    let mut sim_config = simulation_config(dir.join(format!("output-{bldg_id}.csv")));
    sim_config.start_time = start;
    sim_config.reports[0].destination = Destination::Memory;
    let climate = AnnualClimateSummary::new(10.0, 12.0, 3.0).with_ashrae_622_wsf(0.35);
    let weather = WeatherInput::External(ExternalWeatherConfig::new(
        external_site(utc_offset_h),
        climate,
    ));
    DwellingConfig {
        hpxml: InputSource::Path(fixture_hpxml_path()),
        schedule: Some(InputSource::Path(schedule_path)),
        weather,
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(sim_config, None, bldg_id, None),
    }
}

/// An external-weather fleet of `offsets.len()` sample homes plus the
/// configs that built it.
fn external_fleet(
    dir: &Path,
    offsets: &[f64],
    n_threads: usize,
) -> (SteppableFleet, Vec<DwellingConfig>) {
    let configs: Vec<DwellingConfig> = offsets
        .iter()
        .enumerate()
        .map(|(index, &offset_h)| external_home_config(dir, index as i64 + 1, offset_h))
        .collect();
    let (fleet, build_errors) = SteppableFleet::from_configs(configs.clone(), n_threads)
        .expect("the external fleet builds");
    assert!(
        build_errors.is_empty(),
        "every external home builds: {build_errors:?}"
    );
    (fleet, configs)
}

/// The one meter field the batch weather tests observe.
fn observation_fields() -> Vec<String> {
    vec!["total_power_w".to_string()]
}

/// A validated external tick at `timestamp_unix_s` with the required seven
/// observations and no optional authoritative fields.
fn tick_at(timestamp_unix_s: i64, dry_bulb_c: f64) -> WeatherTick {
    WeatherTick::new(timestamp_unix_s, dry_bulb_c, 0.5, 0.0, 0.0, 0.0, 2.0)
}

/// Asserts two step results match field for field, floats on bits.
fn assert_step_bitwise_equal(left: &StepResult, right: &StepResult, label: &str) {
    assert_eq!(left.timestamp, right.timestamp, "{label}: timestamp");
    for (name, a, b) in [
        (
            "net electric power",
            left.net_electric_power_w,
            right.net_electric_power_w,
        ),
        ("hvac heating", left.hvac_heating_w, right.hvac_heating_w),
        ("hvac cooling", left.hvac_cooling_w, right.hvac_cooling_w),
        ("gas power", left.gas_power_w, right.gas_power_w),
    ] {
        assert_eq!(a.to_bits(), b.to_bits(), "{label}: {name}");
    }
    assert_eq!(
        left.zone_temperatures_c.len(),
        right.zone_temperatures_c.len(),
        "{label}: zone count"
    );
    for (slot, ((left_zone, left_temp), (right_zone, right_temp))) in left
        .zone_temperatures_c
        .iter()
        .zip(&right.zone_temperatures_c)
        .enumerate()
    {
        assert_eq!(left_zone, right_zone, "{label}: zone {slot} id");
        assert_eq!(
            left_temp.to_bits(),
            right_temp.to_bits(),
            "{label}: zone {slot} temperature"
        );
    }
}

/// One dwelling's observable state a refused weather call must not move:
/// checkpointed equipment/RNG/thermal state, its clock instant, its last
/// weather, its grid voltage, and its failure/terminal flags.
#[derive(Debug, PartialEq)]
struct DwellingWitness {
    checkpoint: String,
    timestamp_unix_s: i64,
    outdoor_temp_bits: u64,
    grid_voltage_bits: u64,
    rng_word_pos: u128,
    failed: bool,
    has_terminal_error: bool,
}

#[derive(Debug, PartialEq)]
struct FleetWitness {
    dwellings: Vec<DwellingWitness>,
}

fn fleet_witness(fleet: &SteppableFleet) -> FleetWitness {
    FleetWitness {
        dwellings: fleet
            .dwellings
            .iter()
            .map(|dwelling| DwellingWitness {
                checkpoint: match dwelling.save_checkpoint() {
                    Ok(checkpoint) => {
                        serde_json::to_string(&checkpoint).expect("the checkpoint serializes")
                    }
                    Err(err) => format!("checkpoint unavailable: {err}"),
                },
                timestamp_unix_s: dwelling.current_timestamp_unix_s(),
                outdoor_temp_bits: dwelling.latest_env().weather.outdoor_temp_c.to_bits(),
                grid_voltage_bits: dwelling.latest_env().grid.voltage_pu.to_bits(),
                rng_word_pos: dwelling.rng.get_word_pos(),
                failed: dwelling.failed,
                has_terminal_error: dwelling.has_terminal_error(),
            })
            .collect(),
    }
}

/// Asserts a refused weather step left every dwelling, the step counter and
/// the caller's output buffer exactly as they were.
fn assert_refusal_untouched(
    fleet: &SteppableFleet,
    before: &FleetWitness,
    step_before: u64,
    label: &str,
) {
    assert_eq!(
        fleet_witness(fleet),
        *before,
        "{label}: refused weather mutated dwelling state"
    );
    assert_eq!(
        fleet.current_step(),
        step_before,
        "{label}: refused weather advanced the fleet step"
    );
}

/// Calls `step_into_with_weather` with an out buffer pre-seeded to a
/// sentinel slot, asserting the refusal leaves that buffer and the whole
/// fleet untouched.
fn refuse_step_into(
    fleet: &mut SteppableFleet,
    before: &FleetWitness,
    step_before: u64,
    label: &str,
    weather: FleetWeather<'_>,
) -> FleetError {
    let sentinel = Err::<StepResult, SimError>(SimError::Skipped {
        bldg_id: -1,
        message: "sentinel".to_string(),
    });
    let mut out = vec![sentinel.clone()];
    let err = fleet
        .step_into_with_weather(weather, &mut out)
        .expect_err(label);
    assert_eq!(out, vec![sentinel], "{label}: out buffer changed");
    assert_refusal_untouched(fleet, before, step_before, label);
    err
}

/// External-weather fleets step through `step_with_weather` and
/// `step_into_with_weather` with broadcast and per-premise ticks across
/// thread counts, matching each single dwelling bitwise.
#[test]
fn external_fleet_weather_stepping_matches_single_dwellings_across_thread_counts() {
    let _exclusive = exclusive();
    let root = tempdir().expect("temp dir");
    for n_threads in [0usize, 1, 2, 8] {
        let dir = root.path().join(format!("threads-{n_threads}"));
        std::fs::create_dir_all(&dir).expect("thread-count dir");
        let (mut fleet, configs) = external_fleet(&dir, &[-7.0, -7.0], n_threads);
        let mut singles: Vec<Dwelling> = configs
            .iter()
            .map(|config| Dwelling::from_config(config.clone()).expect("the single home builds"))
            .collect();
        assert_eq!(fleet.len(), 2);
        for (index, single) in singles.iter().enumerate() {
            assert_eq!(
                fleet
                    .current_timestamp_unix_s(index)
                    .expect("the premise exists"),
                single.current_timestamp_unix_s(),
                "threads {n_threads}: premise {index} start instant"
            );
        }
        let common = fleet
            .aligned_current_timestamp_unix_s()
            .expect("an aligned fleet has one instant");
        assert_eq!(common, singles[0].current_timestamp_unix_s());

        let ticks = [tick_at(common, 14.0), tick_at(common, 22.5)];
        let results = fleet
            .step_with_weather(FleetWeather::PerPremise(&ticks))
            .expect("the per-premise step succeeds");
        assert_eq!(results.len(), 2);
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(ticks[index]))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                results[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index}, per-premise step"),
            );
        }

        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the fleet stays aligned");
        assert_eq!(ts, singles[0].current_timestamp_unix_s());
        let broadcast = tick_at(ts, 7.5);
        let results = fleet
            .step_with_weather(FleetWeather::Broadcast(broadcast))
            .expect("the broadcast step succeeds");
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(broadcast))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                results[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index}, broadcast step"),
            );
        }

        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the fleet stays aligned");
        let ticks = [tick_at(ts, 18.0), tick_at(ts, 11.0)];
        let mut out = Vec::new();
        fleet
            .step_into_with_weather(FleetWeather::PerPremise(&ticks), &mut out)
            .expect("the reused-results step succeeds");
        assert_eq!(out.len(), 2);
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(ticks[index]))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                out[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index}, into-with-weather step"),
            );
        }
    }
}

/// File-backed fleets accept broadcast and per-premise one-step overrides
/// matching single-dwelling overrides bitwise across thread counts, and
/// revert to the file on the next `FleetWeather::None` step.
#[test]
fn file_backed_fleet_weather_overrides_match_single_dwellings_and_revert() {
    let _exclusive = exclusive();
    let root = tempdir().expect("temp dir");
    for n_threads in [0usize, 1, 2, 8] {
        let dir = root.path().join(format!("file-threads-{n_threads}"));
        std::fs::create_dir_all(&dir).expect("thread-count dir");
        let configs = build_valid_configs(&dir, 2);
        let (mut fleet, build_errors) = SteppableFleet::from_configs(configs.clone(), n_threads)
            .expect("the file fleet builds");
        assert!(build_errors.is_empty());
        let mut singles: Vec<Dwelling> = configs
            .iter()
            .map(|config| Dwelling::from_config(config.clone()).expect("the single home builds"))
            .collect();

        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the file fleet is aligned");
        let broadcast = tick_at(ts, 25.0);
        let results = fleet
            .step_with_weather(FleetWeather::Broadcast(broadcast))
            .expect("the broadcast override step succeeds");
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(broadcast))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                results[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index} broadcast override"),
            );
        }

        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the file fleet is aligned");
        let ticks = [tick_at(ts, 5.0), tick_at(ts, 30.0)];
        let results = fleet
            .step_with_weather(FleetWeather::PerPremise(&ticks))
            .expect("the per-premise override step succeeds");
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(ticks[index]))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                results[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index} per-premise override"),
            );
        }

        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the file fleet is aligned");
        let ticks = [tick_at(ts, 16.0), tick_at(ts, 8.0)];
        let mut out = Vec::new();
        fleet
            .step_into_with_weather(FleetWeather::PerPremise(&ticks), &mut out)
            .expect("the reused-results override step succeeds");
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(ticks[index]))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                out[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index} reused-results override"),
            );
        }

        let observation = fleet
            .observation_plan(&observation_fields())
            .expect("the output layout compiles");
        let mut rows = vec![f64::NAN; fleet.len() * observation.batch().n_fields()];
        let mut scratch = BatchStepScratch::default();
        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the file fleet is aligned");
        let ticks = [tick_at(ts, 2.0), tick_at(ts, 27.0)];
        fleet
            .step_batch_into_with_weather(
                FleetWeather::PerPremise(&ticks),
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                }],
                None,
                None,
                &mut scratch,
            )
            .expect("the batch override step succeeds");
        assert!(scratch.failures().is_empty());
        assert!(rows.iter().all(|value| value.is_finite()));
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(Some(ticks[index]))
                .expect("the single home steps");
            assert_step_bitwise_equal(
                scratch.step_results()[index]
                    .as_ref()
                    .expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index} batch override"),
            );
        }

        let results = fleet
            .step_with_weather(FleetWeather::None)
            .expect("the file step after the overrides succeeds");
        for (index, single) in singles.iter_mut().enumerate() {
            let expected = single
                .step_with_weather(None)
                .expect("the single home reverts to the file");
            assert_step_bitwise_equal(
                results[index].as_ref().expect("the fleet step succeeds"),
                &expected,
                &format!("threads {n_threads}, premise {index} reverted file step"),
            );
        }
        assert_eq!(fleet.current_step(), 5);
    }
}

/// Every preflight failure mode rejects the whole `step_into_with_weather`
/// call with zero partial mutation, leaves `out` untouched, latches no
/// `terminal_error`, and allows a valid retry to succeed.
#[test]
fn fleet_weather_preflight_rejections_are_atomic_and_retryable() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, _configs) = external_fleet(dir.path(), &[-7.0, -7.0], 2);
    let ts = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the fleet is aligned");
    let valid = [tick_at(ts, 5.0), tick_at(ts, 6.0)];
    let step_before = fleet.current_step();
    let before = fleet_witness(&fleet);

    let short = [valid[0]];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "short per-premise slice",
        FleetWeather::PerPremise(&short),
    );
    assert!(
        matches!(
            err,
            FleetError::BatchWeatherLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    let long = [valid[0], valid[1], valid[0]];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "long per-premise slice",
        FleetWeather::PerPremise(&long),
    );
    assert!(
        matches!(
            err,
            FleetError::BatchWeatherLength {
                expected: 2,
                got: 3
            }
        ),
        "got: {err:?}"
    );

    let non_finite = [
        WeatherTick::new(ts, f64::NAN, 0.5, 0.0, 0.0, 0.0, 2.0),
        valid[1],
    ];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "non-finite first premise",
        FleetWeather::PerPremise(&non_finite),
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "got: {err:?}"
    );

    let out_of_bounds = [valid[0], WeatherTick::new(ts, 5.0, 1.5, 0.0, 0.0, 0.0, 2.0)];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "out-of-bounds second premise",
        FleetWeather::PerPremise(&out_of_bounds),
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );

    let bad_dew_point = [tick_at(ts, 5.0).with_dew_point_c(25.0), valid[1]];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "supersaturated dew point",
        FleetWeather::PerPremise(&bad_dew_point),
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "got: {err:?}"
    );

    let stale = [valid[0], tick_at(ts - 1, 6.0)];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "stale second premise",
        FleetWeather::PerPremise(&stale),
    );
    assert!(
        matches!(
            err,
            FleetError::WeatherTimestampMismatch {
                index: 1,
                bldg_id: 2,
                tick_unix_s,
                dwelling_unix_s,
            } if tick_unix_s == ts - 1 && dwelling_unix_s == ts
        ),
        "got: {err:?}"
    );

    let future = [tick_at(ts + 3600, 5.0), valid[1]];
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "future first premise",
        FleetWeather::PerPremise(&future),
    );
    assert!(
        matches!(
            err,
            FleetError::WeatherTimestampMismatch {
                index: 0,
                bldg_id: 1,
                tick_unix_s,
                dwelling_unix_s,
            } if tick_unix_s == ts + 3600 && dwelling_unix_s == ts
        ),
        "got: {err:?}"
    );

    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "stale broadcast",
        FleetWeather::Broadcast(tick_at(ts - 1, 5.0)),
    );
    assert!(
        matches!(
            err,
            FleetError::WeatherTimestampMismatch {
                index: 0,
                bldg_id: 1,
                tick_unix_s,
                dwelling_unix_s,
            } if tick_unix_s == ts - 1 && dwelling_unix_s == ts
        ),
        "got: {err:?}"
    );

    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "future broadcast",
        FleetWeather::Broadcast(tick_at(ts + 3600, 5.0)),
    );
    assert!(
        matches!(
            err,
            FleetError::WeatherTimestampMismatch {
                index: 0,
                bldg_id: 1,
                tick_unix_s,
                dwelling_unix_s,
            } if tick_unix_s == ts + 3600 && dwelling_unix_s == ts
        ),
        "got: {err:?}"
    );

    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "invalid broadcast tick",
        FleetWeather::Broadcast(WeatherTick::new(ts, 5.0, 0.5, 1500.1, 0.0, 0.0, 2.0)),
    );
    assert!(
        matches!(err, FleetError::InvalidBroadcastWeather { .. }),
        "got: {err:?}"
    );

    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "missing tick for external premises",
        FleetWeather::None,
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "got: {err:?}"
    );

    let err = fleet
        .step_with_weather(FleetWeather::Broadcast(tick_at(ts + 1, 5.0)))
        .expect_err("the by-value form shares the atomic preflight");
    assert!(
        matches!(err, FleetError::WeatherTimestampMismatch { index: 0, .. }),
        "got: {err:?}"
    );
    assert_refusal_untouched(&fleet, &before, step_before, "by-value stale broadcast");

    let results = fleet
        .step_with_weather(FleetWeather::PerPremise(&valid))
        .expect("a valid retry after every refusal succeeds");
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(fleet.current_step(), step_before + 1);
}

/// `step_batch_into_with_weather` validates the weather in Phase 1, before
/// any voltage or action row lands: a refused weather argument leaves the
/// homes' grid/occupancy state, every output slot and the scratch untouched,
/// and a valid retry applies the same row cleanly.
#[test]
fn batch_weather_preflight_rejects_before_actions_voltages_or_outputs() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, _configs) = external_fleet(dir.path(), &[-7.0, -7.0], 2);
    let fields = observation_fields();
    let observation = fleet
        .observation_plan(&fields)
        .expect("the output layout compiles");
    let width = observation.batch().n_fields();
    let action_plan = ActionPlan::compile(
        &[("@occupancy".to_string(), "occupancy_multiplier".to_string())],
        &HashMap::from([("@occupancy".to_string(), "OccupancyMultiplier".to_string())]),
        &[(0.0, 3.0)],
    )
    .expect("the occupancy action plan compiles");
    let actions = [1.25, 0.75];
    let voltages = [0.95, 0.95];
    let sentinel = 0.125;
    let mut rows = vec![sentinel; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    let ts = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the fleet is aligned");
    let valid = [tick_at(ts, 5.0), tick_at(ts, 6.0)];
    let step_before = fleet.current_step();
    let before = fleet_witness(&fleet);
    let refuse = |fleet: &mut SteppableFleet,
                  rows: &mut [f64],
                  scratch: &mut BatchStepScratch,
                  label: &str,
                  weather: FleetWeather<'_>|
     -> FleetError {
        let err = fleet
            .step_batch_into_with_weather(
                weather,
                &mut [BatchOutput {
                    plan: &observation,
                    out: rows,
                }],
                Some(&voltages),
                Some((&action_plan, &actions)),
                scratch,
            )
            .expect_err(label);
        assert!(
            rows.iter().all(|&slot| slot == sentinel),
            "{label}: refused batch weather wrote an output slot"
        );
        assert!(
            scratch.failures().is_empty(),
            "{label}: refused batch weather recorded a failure"
        );
        assert!(
            scratch.step_results().is_empty(),
            "{label}: refused batch weather resized the step-result buffer"
        );
        assert_refusal_untouched(fleet, &before, step_before, label);
        err
    };

    let short = [valid[0]];
    let err = refuse(
        &mut fleet,
        &mut rows,
        &mut scratch,
        "batch short per-premise slice",
        FleetWeather::PerPremise(&short),
    );
    assert!(
        matches!(
            err,
            FleetError::BatchWeatherLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    let stale = [valid[0], tick_at(ts - 1, 6.0)];
    let err = refuse(
        &mut fleet,
        &mut rows,
        &mut scratch,
        "batch stale premise tick",
        FleetWeather::PerPremise(&stale),
    );
    assert!(
        matches!(
            err,
            FleetError::WeatherTimestampMismatch {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );

    let err = refuse(
        &mut fleet,
        &mut rows,
        &mut scratch,
        "batch missing external weather",
        FleetWeather::None,
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "got: {err:?}"
    );
    assert_eq!(
        fleet
            .dwellings
            .iter()
            .map(Dwelling::occupancy_multiplier)
            .collect::<Vec<_>>(),
        vec![1.0, 1.0],
        "a refused weather batch step lands no action row"
    );

    fleet
        .step_batch_into_with_weather(
            FleetWeather::PerPremise(&valid),
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&voltages),
            Some((&action_plan, &actions)),
            &mut scratch,
        )
        .expect("the valid batch retry succeeds");
    assert!(
        scratch.failures().is_empty(),
        "the valid retry records no failures: {:?}",
        scratch.failures()
    );
    assert_eq!(scratch.step_results().len(), 2);
    assert!(scratch.step_results().iter().all(Result::is_ok));
    assert_eq!(fleet.current_step(), step_before + 1);
    assert!(rows.iter().all(|value| value.is_finite()));
    assert_eq!(
        fleet
            .dwellings
            .iter()
            .map(Dwelling::occupancy_multiplier)
            .collect::<Vec<_>>(),
        vec![1.25, 0.75],
        "the valid retry lands the action row"
    );
    for (index, dwelling) in fleet.dwellings.iter().enumerate() {
        assert_eq!(
            dwelling.latest_env().grid.voltage_pu.to_bits(),
            voltages[index].to_bits(),
            "premise {index} grid voltage applied"
        );
    }

    // A refusal after a completed batch step leaves the scratch describing
    // that previous step rather than resizing or clearing its result buffer.
    let previous_results = scratch.step_results().to_vec();
    rows.fill(sentinel);
    let ts_next = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the fleet is aligned");
    let step_after = fleet.current_step();
    let after_valid = fleet_witness(&fleet);
    let bad_length = [tick_at(ts_next, 5.0)];
    let err = fleet
        .step_batch_into_with_weather(
            FleetWeather::PerPremise(&bad_length),
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&voltages),
            Some((&action_plan, &actions)),
            &mut scratch,
        )
        .expect_err("the bad-length refusal on the next step");
    assert!(
        matches!(
            err,
            FleetError::BatchWeatherLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );
    assert_eq!(
        scratch.step_results(),
        previous_results.as_slice(),
        "a refused batch weather step preserves the prior completed step's results"
    );
    assert!(scratch.failures().is_empty());
    assert!(rows.iter().all(|&slot| slot == sentinel));
    assert_refusal_untouched(&fleet, &after_valid, step_after, "post-valid batch refusal");
}

/// A dwelling that failed at an earlier step is skipped without blocking the
/// active premises' per-premise or broadcast ticks, even when its clock
/// stopped at a stale instant; a tick supplied for the failed premise still
/// undergoes physical validation and rejects the whole call when invalid.
#[test]
fn failed_dwelling_does_not_block_active_weather_and_its_tick_is_validated() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, _configs) = external_fleet(dir.path(), &[-7.0, -7.0], 2);
    let ts = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the fleet is aligned");
    let ticks = [tick_at(ts, 5.0), tick_at(ts, 6.0)];
    fleet
        .step_with_weather(FleetWeather::PerPremise(&ticks))
        .expect("both premises step once");

    fleet.dwellings[1].failed = true;
    let stopped_ts = fleet.dwellings[1].current_timestamp_unix_s();
    let ts = fleet.dwellings[0].current_timestamp_unix_s();
    let ticks = [tick_at(ts, 10.0), tick_at(stopped_ts, 6.0)];
    let results = fleet
        .step_with_weather(FleetWeather::PerPremise(&ticks))
        .expect("the active premise still steps");
    assert!(results[0].is_ok());
    assert!(matches!(results[1], Err(SimError::Skipped { .. })));
    let active_ts = fleet.dwellings[0].current_timestamp_unix_s();
    assert_ne!(active_ts, stopped_ts);

    let stale_failed = [tick_at(active_ts, 12.0), tick_at(stopped_ts, 6.0)];
    let results = fleet
        .step_with_weather(FleetWeather::PerPremise(&stale_failed))
        .expect("the failed premise's stale tick does not block the active premise");
    assert!(results[0].is_ok());
    assert!(matches!(results[1], Err(SimError::Skipped { .. })));

    let aligned = fleet
        .aligned_current_timestamp_unix_s()
        .expect("failed dwellings do not block the aligned query");
    assert_eq!(aligned, fleet.dwellings[0].current_timestamp_unix_s());
    let results = fleet
        .step_with_weather(FleetWeather::Broadcast(tick_at(aligned, 9.0)))
        .expect("the active premise takes the broadcast tick");
    assert!(results[0].is_ok());
    assert!(matches!(results[1], Err(SimError::Skipped { .. })));

    let active_ts = fleet.dwellings[0].current_timestamp_unix_s();
    let bad_failed_tick = WeatherTick::new(stopped_ts, f64::NAN, 0.5, 0.0, 0.0, 0.0, 2.0);
    let bad_ticks = [tick_at(active_ts, 7.0), bad_failed_tick];
    let step_before = fleet.current_step();
    let before = fleet_witness(&fleet);
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "invalid tick at failed premise",
        FleetWeather::PerPremise(&bad_ticks),
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );

    let valid_ticks = [tick_at(active_ts, 7.0), tick_at(stopped_ts, 6.0)];
    let results = fleet
        .step_with_weather(FleetWeather::PerPremise(&valid_ticks))
        .expect("a valid retry after the failed premise's invalid tick succeeds");
    assert!(results[0].is_ok());
    assert!(matches!(results[1], Err(SimError::Skipped { .. })));

    fleet.dwellings[0].failed = true;
    let err = fleet
        .aligned_current_timestamp_unix_s()
        .expect_err("a fleet with no active dwelling has no common instant");
    assert!(matches!(err, FleetError::NoActiveDwellings), "got: {err:?}");
}

/// A dwelling that latched a `terminal_error` without panicking (`failed == false`)
/// is inactive for weather preflight and alignment: its frozen clock does not
/// block healthy premises' broadcast, per-premise, or file-backed `None` steps,
/// its supplied tick still undergoes physical validation, and it keeps returning
/// `SimError::Engine` on subsequent steps.
#[test]
fn terminal_error_dwelling_does_not_block_active_weather_and_its_tick_is_validated() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");

    // Two external premises at the same offset; premise 1 uses an unattached
    // callback report so step 0 latches `terminal_error` with `failed == false`
    // and leaves its clock frozen at step 0 while premise 0 advances.
    let mut configs = vec![
        external_home_config(dir.path(), 1, -7.0),
        external_home_config(dir.path(), 2, -7.0),
    ];
    configs[1].settings.sim_config.reports[0].destination = Destination::Callback;
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(configs, 2).expect("the fleet builds");
    assert!(build_errors.is_empty(), "build errors: {build_errors:?}");

    let ts0 = fleet
        .aligned_current_timestamp_unix_s()
        .expect("both premises start aligned");
    let step0 = fleet
        .step_with_weather(FleetWeather::Broadcast(tick_at(ts0, 5.0)))
        .expect("step 0 executes");
    assert!(step0[0].is_ok());
    assert!(
        matches!(step0[1], Err(SimError::Engine { bldg_id: 2, .. })),
        "unattached callback report ends premise 1 with SimError::Engine: {:?}",
        step0[1]
    );
    assert!(fleet.dwellings[1].has_terminal_error());
    assert!(!fleet.dwellings[1].failed);

    let active_ts = fleet.dwellings[0].current_timestamp_unix_s();
    let stopped_ts = fleet.dwellings[1].current_timestamp_unix_s();
    assert_ne!(active_ts, stopped_ts);

    // Alignment ignores the ended premise and tracks the active premise.
    let aligned = fleet
        .aligned_current_timestamp_unix_s()
        .expect("a terminal_error premise does not block aligned_current_timestamp_unix_s");
    assert_eq!(aligned, active_ts);

    // Broadcast at the active premise's advancing instant succeeds; the ended
    // premise continues returning SimError::Engine.
    let step1 = fleet
        .step_with_weather(FleetWeather::Broadcast(tick_at(aligned, 8.0)))
        .expect("broadcast weather steps the active premise past a terminal_error peer");
    assert!(step1[0].is_ok());
    assert!(
        matches!(step1[1], Err(SimError::Engine { bldg_id: 2, .. })),
        "got: {:?}",
        step1[1]
    );

    // Per-premise ticks also skip timestamp/weather checks on the ended premise
    // while still physically validating the supplied tick.
    let active_ts = fleet.dwellings[0].current_timestamp_unix_s();
    let valid_pair = [tick_at(active_ts, 9.0), tick_at(active_ts, 9.0)];
    let step2 = fleet
        .step_with_weather(FleetWeather::PerPremise(&valid_pair))
        .expect("per-premise weather steps the active premise past a terminal_error peer");
    assert!(step2[0].is_ok());
    assert!(matches!(step2[1], Err(SimError::Engine { bldg_id: 2, .. })));

    let active_ts = fleet.dwellings[0].current_timestamp_unix_s();
    let bad_ended_tick = WeatherTick::new(stopped_ts, f64::NAN, 0.5, 0.0, 0.0, 0.0, 2.0);
    let bad_pair = [tick_at(active_ts, 7.0), bad_ended_tick];
    let step_before = fleet.current_step();
    let before = fleet_witness(&fleet);
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "invalid tick at terminal_error premise",
        FleetWeather::PerPremise(&bad_pair),
    );
    assert!(
        matches!(
            err,
            FleetError::InvalidWeather {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );

    // Mixed fleet: an ended external premise must not block `FleetWeather::None`
    // for an active file-backed premise.
    let mixed_dir = tempdir().expect("mixed temp dir");
    let mut mixed_configs = build_valid_configs(mixed_dir.path(), 2);
    mixed_configs[0].settings.sim_config.reports[0].destination = Destination::Memory;
    mixed_configs[1].settings.sim_config.reports[0].destination = Destination::Callback;
    let climate = AnnualClimateSummary::new(10.0, 12.0, 3.0).with_ashrae_622_wsf(0.35);
    mixed_configs[1].weather =
        WeatherInput::External(ExternalWeatherConfig::new(external_site(-7.0), climate));
    let (mut mixed, errors) =
        SteppableFleet::from_configs(mixed_configs, 2).expect("mixed fleet builds");
    assert!(errors.is_empty(), "mixed build errors: {errors:?}");
    let mixed_ts0 = mixed
        .aligned_current_timestamp_unix_s()
        .expect("mixed fleet starts aligned");
    let mixed_step0 = mixed
        .step_with_weather(FleetWeather::Broadcast(tick_at(mixed_ts0, 5.0)))
        .expect("mixed step 0 executes");
    assert!(mixed_step0[0].is_ok());
    assert!(matches!(
        mixed_step0[1],
        Err(SimError::Engine { bldg_id: 2, .. })
    ));
    assert!(mixed.dwellings[1].has_terminal_error());
    assert!(!mixed.dwellings[1].failed);
    let mixed_step1 = mixed
        .step_with_weather(FleetWeather::None)
        .expect("FleetWeather::None steps the active file-backed premise once the external peer has terminal_error");
    assert!(mixed_step1[0].is_ok());
    assert!(matches!(
        mixed_step1[1],
        Err(SimError::Engine { bldg_id: 2, .. })
    ));

    // When every premise has latched a terminal error, no active dwelling remains.
    let all_ended_dir = tempdir().expect("all ended dir");
    let mut all_ended_cfg = external_home_config(all_ended_dir.path(), 1, -7.0);
    all_ended_cfg.settings.sim_config.reports[0].destination = Destination::Callback;
    let (mut all_ended, errors) =
        SteppableFleet::from_configs(vec![all_ended_cfg], 1).expect("fleet builds");
    assert!(errors.is_empty());
    let ts = all_ended.dwellings[0].current_timestamp_unix_s();
    let res = all_ended
        .step_with_weather(FleetWeather::Broadcast(tick_at(ts, 5.0)))
        .expect("step 0 latches terminal_error");
    assert!(matches!(res[0], Err(SimError::Engine { bldg_id: 1, .. })));
    assert!(all_ended.dwellings[0].has_terminal_error());
    let err = all_ended
        .aligned_current_timestamp_unix_s()
        .expect_err("a fleet whose dwellings all ended with terminal_error has no active instant");
    assert!(matches!(err, FleetError::NoActiveDwellings), "got: {err:?}");
}

/// A mixed-offset fleet steps with per-premise ticks matched against each
/// premise's own UTC instant; broadcast fails closed atomically when the
/// active premises stand at different instants.
#[test]
fn mixed_offset_fleet_uses_per_premise_ticks_and_rejects_broadcast_atomically() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, configs) = external_fleet(dir.path(), &[-7.0, -5.0], 2);
    let mut singles: Vec<Dwelling> = configs
        .iter()
        .map(|config| Dwelling::from_config(config.clone()).expect("the single home builds"))
        .collect();
    let ts0 = fleet.current_timestamp_unix_s(0).expect("premise 0 exists");
    let ts1 = fleet.current_timestamp_unix_s(1).expect("premise 1 exists");
    assert_eq!(ts0 - ts1, 2 * 3600, "the premises start two hours apart");
    let err = fleet
        .aligned_current_timestamp_unix_s()
        .expect_err("a mixed-offset fleet has no common UTC instant");
    assert!(
        matches!(
            err,
            FleetError::UnalignedPremiseTimestamps {
                index: 1,
                bldg_id: 2,
                expected_unix_s,
                timestamp_unix_s,
            } if expected_unix_s == ts0 && timestamp_unix_s == ts1
        ),
        "got: {err:?}"
    );
    let err = fleet
        .current_timestamp_unix_s(2)
        .expect_err("a missing premise is refused");
    assert!(
        matches!(err, FleetError::NoSuchHome { index: 2, len: 2 }),
        "got: {err:?}"
    );

    let ticks = [tick_at(ts0, 12.0), tick_at(ts1, 18.0)];
    let results = fleet
        .step_with_weather(FleetWeather::PerPremise(&ticks))
        .expect("per-premise ticks match each mixed-offset premise");
    for (index, single) in singles.iter_mut().enumerate() {
        let expected = single
            .step_with_weather(Some(ticks[index]))
            .expect("the single home steps");
        assert_step_bitwise_equal(
            results[index].as_ref().expect("the fleet step succeeds"),
            &expected,
            &format!("mixed-offset premise {index}"),
        );
    }
    let ts0_next = fleet.current_timestamp_unix_s(0).expect("premise 0 exists");
    let ts1_next = fleet.current_timestamp_unix_s(1).expect("premise 1 exists");
    assert_eq!(ts0_next, ts0 + 60);
    assert_eq!(ts1_next, ts1 + 60);

    let step_before = fleet.current_step();
    let before = fleet_witness(&fleet);
    let err = refuse_step_into(
        &mut fleet,
        &before,
        step_before,
        "mixed-offset broadcast",
        FleetWeather::Broadcast(tick_at(ts0_next, 9.0)),
    );
    assert!(
        matches!(
            err,
            FleetError::WeatherTimestampMismatch {
                index: 1,
                bldg_id: 2,
                tick_unix_s,
                dwelling_unix_s,
            } if tick_unix_s == ts0_next && dwelling_unix_s == ts1_next
        ),
        "got: {err:?}"
    );

    let retry = [tick_at(ts0_next, 9.0), tick_at(ts1_next, 4.0)];
    let results = fleet
        .step_with_weather(FleetWeather::PerPremise(&retry))
        .expect("the valid per-premise retry succeeds");
    for (index, single) in singles.iter_mut().enumerate() {
        let expected = single
            .step_with_weather(Some(retry[index]))
            .expect("the single home steps");
        assert_step_bitwise_equal(
            results[index].as_ref().expect("the fleet step succeeds"),
            &expected,
            &format!("mixed-offset retry premise {index}"),
        );
    }
}

/// `step_batch_into_with_weather` steps external-weather fleets with
/// broadcast and per-premise ticks across thread counts, matching each
/// single dwelling's `step_with_weather` bitwise and filling the output rows.
#[test]
fn batch_weather_stepping_matches_single_dwellings_across_thread_counts() {
    let _exclusive = exclusive();
    let root = tempdir().expect("temp dir");
    let fields = observation_fields();
    let width = fields.len();
    for n_threads in [0usize, 1, 2, 8] {
        let dir = root.path().join(format!("batch-threads-{n_threads}"));
        std::fs::create_dir_all(&dir).expect("thread-count dir");
        let (mut fleet, configs) = external_fleet(&dir, &[-7.0, -7.0], n_threads);
        let mut singles: Vec<Dwelling> = configs
            .iter()
            .map(|config| Dwelling::from_config(config.clone()).expect("the single home builds"))
            .collect();
        let observation = fleet
            .observation_plan(&fields)
            .expect("the output layout compiles");
        let mut rows = vec![f64::NAN; fleet.len() * width];
        let mut scratch = BatchStepScratch::default();

        for step in 0..3 {
            let ts = fleet
                .aligned_current_timestamp_unix_s()
                .expect("the fleet is aligned");
            let ticks = match step {
                0 => [tick_at(ts, 15.0), tick_at(ts, 15.0)],
                1 => [tick_at(ts, 10.0), tick_at(ts, 20.0)],
                _ => [tick_at(ts, 21.0), tick_at(ts, 9.0)],
            };
            let weather = if step == 0 {
                FleetWeather::Broadcast(ticks[0])
            } else {
                FleetWeather::PerPremise(&ticks)
            };
            fleet
                .step_batch_into_with_weather(
                    weather,
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    None,
                    None,
                    &mut scratch,
                )
                .unwrap_or_else(|err| {
                    panic!("threads {n_threads}, step {step}: batch weather step failed: {err:?}")
                });
            assert!(scratch.failures().is_empty());
            assert_eq!(scratch.step_results().len(), 2);
            for (index, single) in singles.iter_mut().enumerate() {
                let expected = single
                    .step_with_weather(Some(ticks[index]))
                    .expect("the single home steps");
                assert_step_bitwise_equal(
                    scratch.step_results()[index]
                        .as_ref()
                        .expect("the batch step succeeds"),
                    &expected,
                    &format!("threads {n_threads}, step {step}, premise {index}"),
                );
            }
            assert!(
                rows.iter().all(|value| value.is_finite()),
                "threads {n_threads}, step {step}: every output slot is filled"
            );
        }
    }
}

/// Steady-state `step_into_with_weather` and `step_batch_into_with_weather`
/// allocate exactly what `step_into` and `step_batch_into` already allocate
/// over identical fleets and step indices.
#[test]
fn weather_stepping_adds_no_steady_state_allocation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = observation_fields();
    let width = fields.len();
    let measured_steps = 3usize;

    let mut plain_step = SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 0)
        .expect("the plain step fleet builds")
        .0;
    let mut weather_step = SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 0)
        .expect("the weather step fleet builds")
        .0;
    let mut plain_batch = SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 0)
        .expect("the plain batch fleet builds")
        .0;
    let mut weather_batch = SteppableFleet::from_configs(build_valid_configs(dir.path(), 2), 0)
        .expect("the weather batch fleet builds")
        .0;
    let plain_observation = plain_batch
        .observation_plan(&fields)
        .expect("the plain layout compiles");
    let weather_observation = weather_batch
        .observation_plan(&fields)
        .expect("the weather layout compiles");
    let mut plain_rows = vec![f64::NAN; plain_batch.len() * width];
    let mut weather_rows = vec![f64::NAN; weather_batch.len() * width];
    let mut plain_scratch = BatchStepScratch::default();
    let mut weather_scratch = BatchStepScratch::default();
    let mut plain_results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();
    let mut weather_results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();

    let measurement_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("the one-worker measurement pool builds");
    measurement_pool.install(|| {
        let ts = plain_step
            .aligned_current_timestamp_unix_s()
            .expect("the plain fleet is aligned");
        let warm_ticks = [tick_at(ts, 5.0), tick_at(ts, 5.0)];
        plain_step
            .step_into(&mut plain_results)
            .expect("the plain warm step");
        weather_step
            .step_into_with_weather(FleetWeather::PerPremise(&warm_ticks), &mut weather_results)
            .expect("the weather warm step");
        plain_batch
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &plain_observation,
                    out: &mut plain_rows,
                }],
                None,
                None,
                &mut plain_scratch,
            )
            .expect("the plain batch warm step");
        weather_batch
            .step_batch_into_with_weather(
                FleetWeather::PerPremise(&warm_ticks),
                &mut [BatchOutput {
                    plan: &weather_observation,
                    out: &mut weather_rows,
                }],
                None,
                None,
                &mut weather_scratch,
            )
            .expect("the weather batch warm step");

        let base_ts = plain_step
            .aligned_current_timestamp_unix_s()
            .expect("the plain fleet is aligned");
        let step_seconds = plain_step.time_res_s() as i64;

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the fleet test binary installs the counting allocator");
        for _ in 0..measured_steps {
            plain_step
                .step_into(&mut plain_results)
                .expect("the plain step runs");
        }
        let after_plain_step = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");

        for step in 0..measured_steps {
            let ts = base_ts + step as i64 * step_seconds;
            let ticks = [tick_at(ts, 5.0), tick_at(ts, 5.0)];
            weather_step
                .step_into_with_weather(FleetWeather::PerPremise(&ticks), &mut weather_results)
                .expect("the weather step runs");
        }
        let after_weather_step = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");

        let before_batch = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        for _ in 0..measured_steps {
            plain_batch
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &plain_observation,
                        out: &mut plain_rows,
                    }],
                    None,
                    None,
                    &mut plain_scratch,
                )
                .expect("the plain batch step runs");
        }
        let after_plain_batch = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");

        for step in 0..measured_steps {
            let ts = base_ts + step as i64 * step_seconds;
            let ticks = [tick_at(ts, 5.0), tick_at(ts, 5.0)];
            weather_batch
                .step_batch_into_with_weather(
                    FleetWeather::PerPremise(&ticks),
                    &mut [BatchOutput {
                        plan: &weather_observation,
                        out: &mut weather_rows,
                    }],
                    None,
                    None,
                    &mut weather_scratch,
                )
                .expect("the weather batch step runs");
        }
        let after_weather_batch = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");

        let plain_step_allocations = after_plain_step - before;
        let weather_step_allocations = after_weather_step - after_plain_step;
        assert!(
            plain_step_allocations > 0,
            "the plain step window must see the step path's own allocations"
        );
        assert_eq!(
            weather_step_allocations, plain_step_allocations,
            "step_into_with_weather allocated {weather_step_allocations} times against \
             step_into's {plain_step_allocations}"
        );
        let plain_batch_allocations = after_plain_batch - before_batch;
        let weather_batch_allocations = after_weather_batch - after_plain_batch;
        assert!(
            plain_batch_allocations > 0,
            "the plain batch window must see the batch path's own allocations"
        );
        assert_eq!(
            weather_batch_allocations, plain_batch_allocations,
            "step_batch_into_with_weather allocated {weather_batch_allocations} times \
             against step_batch_into's {plain_batch_allocations}"
        );
    });
}

/// `Fleet::simulate` refuses any external-weather premise fail-closed before
/// the thread pool, pre-pass or any home runs.
#[test]
fn fleet_simulate_rejects_external_weather_before_running() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    write_fleet_inputs(dir.path());
    let file_home = roster_home(dir.path(), fixture_hpxml_path(), 1, None);
    let external_home = external_home_config(dir.path(), 2, -7.0);
    for (label, configs) in [
        (
            "external first",
            vec![external_home.clone(), file_home.clone()],
        ),
        (
            "external second",
            vec![file_home.clone(), external_home.clone()],
        ),
        ("external only", vec![external_home.clone()]),
    ] {
        let expected_index = if label == "external second" { 1 } else { 0 };
        let progress = Arc::new(AtomicUsize::new(0));
        let progress_for_callback = Arc::clone(&progress);
        let fleet = Fleet::from_buildings(configs)
            .expect("the homes carry no reserved report or shared destination")
            .with_progress(move |_, _| {
                progress_for_callback.fetch_add(1, Ordering::Relaxed);
            });
        for n_threads in [0usize, 1] {
            let err = fleet
                .simulate(&minutes_15(), n_threads, chunk(64))
                .expect_err(label);
            assert!(
                matches!(
                    err,
                    FleetError::ExternalWeatherUnsupported { index, bldg_id }
                        if index == expected_index && bldg_id == 2
                ),
                "{label}: got {err:?}"
            );
            assert_eq!(
                progress.load(Ordering::Relaxed),
                0,
                "{label}: no home ran before the refusal"
            );
        }
    }
}

/// A full-fleet snapshot taken during external-weather stepping restores the
/// whole fleet counterfactually: the same subsequent ticks reproduce the
/// uninterrupted branch bitwise, a divergent tick branch differs, and the
/// next restore returns to the captured state.
#[test]
fn external_weather_snapshot_restore_rolls_back_counterfactually() {
    let _exclusive = exclusive();
    let root = tempdir().expect("temp dir");
    let dir = root.path().join("external-snapshot");
    std::fs::create_dir_all(&dir).expect("test dir");
    let configs: Vec<DwellingConfig> = (0..2)
        .map(|index| {
            let mut config = external_home_config(&dir, index + 1, -7.0);
            for report in &mut config.settings.sim_config.reports {
                report.destination = Destination::Memory;
            }
            config
        })
        .collect();
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(configs, 0).expect("the external fleet builds");
    assert!(build_errors.is_empty(), "every external home builds");

    for step in 0..2 {
        let ts = fleet
            .aligned_current_timestamp_unix_s()
            .expect("the external fleet is aligned");
        let ticks = [
            tick_at(ts, 8.0 + step as f64),
            tick_at(ts, 12.0 + step as f64),
        ];
        let results = fleet
            .step_with_weather(FleetWeather::PerPremise(&ticks))
            .expect("the pre-snapshot external step succeeds");
        assert!(results.iter().all(Result::is_ok));
    }
    assert_eq!(fleet.current_step(), 2);

    let snapshot = fleet.snapshot_state(None).expect("the fleet snapshots");
    let ts = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the external fleet is aligned");
    let ticks = [tick_at(ts, 6.5), tick_at(ts, 14.5)];
    let forward = fleet
        .step_with_weather(FleetWeather::PerPremise(&ticks))
        .expect("the forward external step succeeds");

    fleet
        .restore_state(&snapshot, None)
        .expect("the external snapshot restores");
    assert_eq!(fleet.current_step(), 2);
    assert_eq!(
        fleet
            .aligned_current_timestamp_unix_s()
            .expect("the restored external fleet is aligned"),
        ts
    );
    let replay = fleet
        .step_with_weather(FleetWeather::PerPremise(&ticks))
        .expect("the replayed external step succeeds");
    for index in 0..2 {
        assert_step_bitwise_equal(
            forward[index].as_ref().expect("the forward step succeeds"),
            replay[index].as_ref().expect("the replay step succeeds"),
            &format!("restored external premise {index}"),
        );
    }

    fleet
        .restore_state(&snapshot, None)
        .expect("the external snapshot restores again");
    let divergent_ticks = [tick_at(ts, 27.0), tick_at(ts, 27.0)];
    let divergent = fleet
        .step_with_weather(FleetWeather::PerPremise(&divergent_ticks))
        .expect("the divergent external step succeeds");
    assert_ne!(
        forward[0].as_ref().expect("the forward step succeeds"),
        divergent[0].as_ref().expect("the divergent step succeeds"),
        "the divergent tick branch must change the trajectory"
    );

    fleet
        .restore_state(&snapshot, None)
        .expect("the external snapshot restores a third time");
    let retried = fleet
        .step_with_weather(FleetWeather::PerPremise(&ticks))
        .expect("the retried external step succeeds");
    for index in 0..2 {
        assert_step_bitwise_equal(
            forward[index].as_ref().expect("the forward step succeeds"),
            retried[index].as_ref().expect("the retried step succeeds"),
            &format!("retried external premise {index}"),
        );
    }
}

/// A file-backed fleet snapshot taken after a one-step tick override restores
/// the fleet counterfactually; the next no-weather step reads the file again,
/// and restoring the same snapshot reproduces the file-driven branch bitwise.
#[test]
fn file_backed_tick_override_snapshot_restore_rolls_back_counterfactually() {
    let _exclusive = exclusive();
    let root = tempdir().expect("temp dir");
    let dir = root.path().join("file-override-snapshot");
    std::fs::create_dir_all(&dir).expect("test dir");
    let mut configs = build_valid_configs(&dir, 2);
    for config in &mut configs {
        for report in &mut config.settings.sim_config.reports {
            report.destination = Destination::Memory;
        }
    }
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(configs, 0).expect("the file-backed fleet builds");
    assert!(build_errors.is_empty(), "every fixture home builds");

    let ts = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the file fleet is aligned");
    let override_tick = tick_at(ts, 25.0);
    let overridden = fleet
        .step_with_weather(FleetWeather::PerPremise(&[override_tick, override_tick]))
        .expect("the override step succeeds");
    assert!(overridden.iter().all(Result::is_ok));
    let snapshot = fleet.snapshot_state(None).expect("the fleet snapshots");
    assert_eq!(fleet.current_step(), 1);

    let next_ts = fleet
        .aligned_current_timestamp_unix_s()
        .expect("the file fleet is aligned");
    let forward = fleet
        .step_with_weather(FleetWeather::None)
        .expect("the file-driven step succeeds");
    fleet
        .restore_state(&snapshot, None)
        .expect("the file snapshot restores");
    assert_eq!(fleet.current_step(), 1);
    assert_eq!(
        fleet
            .aligned_current_timestamp_unix_s()
            .expect("the restored file fleet is aligned"),
        next_ts
    );
    let replay = fleet
        .step_with_weather(FleetWeather::None)
        .expect("the replayed file-driven step succeeds");
    for index in 0..2 {
        assert_step_bitwise_equal(
            forward[index].as_ref().expect("the forward step succeeds"),
            replay[index].as_ref().expect("the replay step succeeds"),
            &format!("restored file premise {index}"),
        );
    }

    fleet
        .restore_state(&snapshot, None)
        .expect("the file snapshot restores again");
    let divergent_tick = tick_at(next_ts, -10.0);
    let divergent = fleet
        .step_with_weather(FleetWeather::PerPremise(&[divergent_tick, divergent_tick]))
        .expect("the divergent override step succeeds");
    assert_ne!(
        forward[0].as_ref().expect("the forward step succeeds"),
        divergent[0].as_ref().expect("the divergent step succeeds"),
        "the divergent override must change the trajectory"
    );

    fleet
        .restore_state(&snapshot, None)
        .expect("the file snapshot restores a third time");
    let retried = fleet
        .step_with_weather(FleetWeather::None)
        .expect("the retried file-driven step succeeds");
    for index in 0..2 {
        assert_step_bitwise_equal(
            forward[index].as_ref().expect("the forward step succeeds"),
            retried[index].as_ref().expect("the retried step succeeds"),
            &format!("retried file premise {index}"),
        );
    }
}
