//! External weather and one-shot tick checkpoint continuity: restored
//! dwellings resume bitwise, retain or clear the recorded tick according to
//! the source, and reject corrupted tick records without mutation.

use chrono::{DateTime, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig};
use hares_input::{
    AnnualClimateSummary, ExternalWeatherConfig, SiteLocation, WeatherInput, WeatherTick,
};

mod common;

use common::{
    ResumeCase, assert_weather_bitwise_equal, assert_zones_bitwise_equal, repo_root,
    resumable_dwelling_config, resume_home_dir,
};

// ---------------------------------------------------------------------------
// External weather and one-shot tick checkpoint continuity
// ---------------------------------------------------------------------------

fn case_start_time(case: &ResumeCase) -> DateTime<FixedOffset> {
    FixedOffset::west_opt(case.utc_offset_west_h * 3600)
        .expect("valid offset")
        .with_ymd_and_hms(2018, case.month, case.day, 0, 0, 0)
        .single()
        .expect("valid start time")
}

fn resumable_external_config(
    case: &ResumeCase,
    initial_weather: Option<WeatherTick>,
) -> DwellingConfig {
    let weather_path = repo_root()
        .join("tests/fixtures/resstock/2025.1/weather")
        .join(case.weather_file);
    let building = hares_input::parse_hpxml(&case.hpxml_path).expect("the HPXML parses");
    let weather = hares_input::parse_weather(&weather_path).expect("the weather parses");
    let site: SiteLocation = hares_input::resolve_site_location(
        &building.site,
        &weather.meta,
        &hares_input::SiteLocationOverride::default(),
    );
    let climate = AnnualClimateSummary::new(10.0, 12.0, 3.0).with_ashrae_622_wsf(0.35);
    let mut external = ExternalWeatherConfig::new(site, climate);
    if let Some(tick) = initial_weather {
        external = external.with_initial_weather(tick);
    }
    let mut config = resumable_dwelling_config(case);
    config.weather = WeatherInput::External(external);
    config
}

fn external_tick(timestamp_unix_s: i64, step: usize) -> WeatherTick {
    let phase = step as f64;
    WeatherTick::new(
        timestamp_unix_s,
        -4.0 + 1.25 * phase,
        0.55,
        80.0 + 5.0 * phase,
        60.0 + 4.0 * phase,
        20.0 + 1.0 * phase,
        2.5 + 0.1 * phase,
    )
    .with_pressure_kpa(95.0 + 0.1 * phase)
    .with_dew_point_c(-8.0 + 0.5 * phase)
    .with_sky_temp_c(-20.0 + 0.5 * phase)
    .with_opaque_sky_cover(2.0 + (step % 5) as f64)
}

/// A tick-driven external-weather checkpoint restores `latest_env` at the
/// preceding step bitwise, continues bitwise against the uninterrupted run,
/// and still refuses to step until a fresh tick matches the current epoch.
#[test]
fn external_weather_checkpoint_resumes_bitwise_and_requires_a_fresh_tick() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 3,
    };
    let start_ts = case_start_time(&case).timestamp();
    let initial = WeatherTick::new(start_ts, -9.0, 0.4, 0.0, 0.0, 0.0, 1.5).with_dew_point_c(-15.0);
    let config = resumable_external_config(&case, Some(initial));
    let mut continuous = Dwelling::from_config(config.clone()).expect("build external dwelling");

    let start_checkpoint = continuous
        .save_checkpoint()
        .expect("save run-start checkpoint");
    assert!(
        start_checkpoint.last_external_weather.is_none(),
        "a run-start checkpoint carries no committed tick"
    );
    let mut start_target = Dwelling::from_config(config.clone()).expect("build run-start target");
    start_target
        .step_with_weather(Some(external_tick(start_ts, 0)))
        .expect("target step before run-start restore");
    start_target
        .load_checkpoint(start_checkpoint)
        .expect("restore the external run-start checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &start_target.latest_env().weather,
        "external run-start restore uses the assembly initial weather",
    );
    assert_zones_bitwise_equal(
        &continuous.latest_env().zones,
        &start_target.latest_env().zones,
        "external run-start restore keeps the assembly zones bitwise",
    );
    assert_eq!(
        start_target.latest_env().current_time,
        continuous.latest_env().current_time,
        "external run-start restore keeps the assembly ambient time",
    );
    assert_eq!(start_target.current_timestamp_unix_s(), start_ts);

    for step in 0..case.checkpoint_step {
        let ts = continuous.current_timestamp_unix_s();
        continuous
            .step_with_weather(Some(external_tick(ts, step)))
            .expect("continuous external step");
    }
    let checkpoint = continuous
        .save_checkpoint()
        .expect("save external checkpoint");
    let last_tick = external_tick(start_ts + 900 * 2, 2);
    assert_eq!(
        checkpoint.last_external_weather,
        Some(last_tick),
        "the checkpoint carries the last committed tick verbatim"
    );

    let mut restored = Dwelling::from_config(config.clone()).expect("build restore target");
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("restore the external checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &restored.latest_env().weather,
        "restored external latest_env",
    );
    assert_zones_bitwise_equal(
        &continuous.latest_env().zones,
        &restored.latest_env().zones,
        "restored external zones",
    );

    let before_refused = restored
        .save_checkpoint()
        .expect("save before refused steps");
    assert_eq!(
        before_refused.last_external_weather, checkpoint.last_external_weather,
        "a restored dwelling preserves the historical tick in its next checkpoint"
    );
    for (label, result) in [
        ("step()", restored.step().map(|_| ())),
        (
            "step_with_weather(None)",
            restored.step_with_weather(None).map(|_| ()),
        ),
    ] {
        let err = result.expect_err("external restore requires a fresh tick");
        assert!(err.to_string().contains("WeatherTick"), "{label}: {err}");
    }
    assert_eq!(
        restored
            .save_checkpoint()
            .expect("save after refused steps"),
        before_refused,
        "refused external steps leave the restored dwelling unchanged"
    );

    for step in case.checkpoint_step..case.checkpoint_step + 3 {
        let ts = continuous.current_timestamp_unix_s();
        assert_eq!(restored.current_timestamp_unix_s(), ts);
        let tick = external_tick(ts, step);
        let expected = continuous
            .step_with_weather(Some(tick))
            .expect("continuous post-checkpoint step");
        let actual = restored
            .step_with_weather(Some(tick))
            .expect("restored post-checkpoint step");
        common::assert_step_bitwise(&actual, &expected, &format!("external step {step}"));
        assert_weather_bitwise_equal(
            &continuous.latest_env().weather,
            &restored.latest_env().weather,
            &format!("external step {step} weather"),
        );
        assert_zones_bitwise_equal(
            &continuous.latest_env().zones,
            &restored.latest_env().zones,
            &format!("external step {step} zones"),
        );
    }

    // restore_building_state resets the segment to the step-0 baseline and
    // clears the historical tick.
    let mut segment = Dwelling::from_config(config.clone()).expect("build segment target");
    segment
        .step_with_weather(Some(external_tick(start_ts, 0)))
        .expect("segment target step");
    segment
        .restore_building_state(&checkpoint)
        .expect("restore building state from an external checkpoint");
    assert!(
        segment
            .save_checkpoint()
            .expect("save segment")
            .last_external_weather
            .is_none(),
        "restore_building_state clears last_external_weather"
    );
    let baseline = Dwelling::from_config(config).expect("build step-0 baseline");
    assert_eq!(segment.current_timestamp_unix_s(), start_ts);
    assert_weather_bitwise_equal(
        &baseline.latest_env().weather,
        &segment.latest_env().weather,
        "restore_building_state resets external weather to the step-0 baseline",
    );
}

/// A file-backed tick override checkpoint restores the overridden step
/// bitwise, a following file step clears the recorded tick, and
/// restore_building_state resets to the step-0 baseline.
#[test]
fn file_backed_tick_override_checkpoint_resumes_and_clears_on_a_file_step() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 4,
    };
    let config = resumable_dwelling_config(&case);
    let mut continuous = Dwelling::from_config(config.clone()).expect("build file dwelling");
    continuous.step().expect("file step 0");
    continuous.step().expect("file step 1");

    let ts = continuous.current_timestamp_unix_s();
    let override_tick = WeatherTick::new(ts, 8.25, 0.42, 180.0, 120.0, 35.0, 4.5)
        .with_pressure_kpa(96.0)
        .with_dew_point_c(-1.0)
        .with_sky_temp_c(-12.0)
        .with_opaque_sky_cover(4.0);
    continuous
        .step_with_weather(Some(override_tick))
        .expect("file-backed override step");
    let checkpoint = continuous
        .save_checkpoint()
        .expect("save override checkpoint");
    assert_eq!(
        checkpoint.last_external_weather,
        Some(override_tick),
        "the checkpoint stores the tick verbatim including optional authoritative fields"
    );

    let mut restored = Dwelling::from_config(config.clone()).expect("build restore target");
    restored.step().expect("target step before restore");
    restored
        .load_checkpoint(checkpoint.clone())
        .expect("restore the override checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &restored.latest_env().weather,
        "restored file-backed override latest_env",
    );
    assert_zones_bitwise_equal(
        &continuous.latest_env().zones,
        &restored.latest_env().zones,
        "restored file-backed override zones",
    );

    let expected_next = continuous
        .step()
        .expect("continuous file step after override");
    let actual_next = restored.step().expect("restored file step after override");
    common::assert_step_bitwise(&actual_next, &expected_next, "file step after override");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &restored.latest_env().weather,
        "file step after override weather",
    );
    let after_file_checkpoint = continuous.save_checkpoint().expect("save after file step");
    assert!(
        after_file_checkpoint.last_external_weather.is_none(),
        "a following file-driven step clears last_external_weather"
    );
    let mut after_file_restored =
        Dwelling::from_config(config.clone()).expect("build post-file restore target");
    after_file_restored
        .load_checkpoint(after_file_checkpoint)
        .expect("restore the file-step checkpoint");
    assert_weather_bitwise_equal(
        &continuous.latest_env().weather,
        &after_file_restored.latest_env().weather,
        "restored file-step latest_env",
    );

    let mut segment = Dwelling::from_config(config.clone()).expect("build segment target");
    segment.step().expect("segment target step");
    segment
        .restore_building_state(&checkpoint)
        .expect("restore building state from an override checkpoint");
    assert!(
        segment
            .save_checkpoint()
            .expect("save segment")
            .last_external_weather
            .is_none(),
        "restore_building_state clears last_external_weather"
    );
    let baseline = Dwelling::from_config(config).expect("build step-0 baseline");
    assert_eq!(
        segment.current_timestamp_unix_s(),
        baseline.current_timestamp_unix_s()
    );
    assert_weather_bitwise_equal(
        &baseline.latest_env().weather,
        &segment.latest_env().weather,
        "restore_building_state resets file-backed weather to the step-0 baseline",
    );
}

/// A building-only restore into a later segment discards the donor's tick
/// history rather than checking its timestamp against the new segment clock.
#[test]
fn building_state_restore_discards_prior_segment_tick_history() {
    let donor_case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 2,
    };
    let donor_config = resumable_dwelling_config(&donor_case);
    let mut donor = Dwelling::from_config(donor_config).expect("build donor");
    donor.step().expect("donor file step");
    let tick = WeatherTick::new(
        donor.current_timestamp_unix_s(),
        8.25,
        0.42,
        180.0,
        120.0,
        35.0,
        4.5,
    )
    .with_dew_point_c(-1.0);
    donor
        .step_with_weather(Some(tick))
        .expect("donor override step");
    let checkpoint = donor.save_checkpoint().expect("save donor checkpoint");

    let next_segment_case = ResumeCase {
        day: donor_case.day + 1,
        ..donor_case
    };
    let next_segment_config = resumable_dwelling_config(&next_segment_case);
    let mut next_segment =
        Dwelling::from_config(next_segment_config.clone()).expect("build next segment");
    next_segment
        .restore_building_state(&checkpoint)
        .expect("the later segment ignores the donor's historical tick");

    assert_eq!(
        next_segment.current_timestamp_unix_s(),
        case_start_time(&next_segment_case).timestamp()
    );
    assert!(
        next_segment
            .save_checkpoint()
            .expect("save next segment")
            .last_external_weather
            .is_none(),
        "the new segment starts without historical tick state"
    );
    let baseline = Dwelling::from_config(next_segment_config).expect("build segment baseline");
    assert_weather_bitwise_equal(
        &baseline.latest_env().weather,
        &next_segment.latest_env().weather,
        "the later segment restores its own step-0 weather",
    );
}

/// Corrupted or inconsistent `last_external_weather` checkpoints fail a full
/// restore before mutating the target. Physical corruption and a v41 version
/// also fail building-state restore; its discarded history needs no clock or
/// source-presence checks.
#[test]
fn invalid_recorded_weather_ticks_are_rejected_without_mutation() {
    let case = ResumeCase {
        hpxml_path: resume_home_dir().join("home.xml"),
        weather_file: "G0600770_2018.csv",
        utc_offset_west_h: 8,
        month: 1,
        day: 15,
        checkpoint_step: 2,
    };
    let start_ts = case_start_time(&case).timestamp();
    let config = resumable_external_config(&case, None);
    let mut donor = Dwelling::from_config(config.clone()).expect("build donor external dwelling");
    for step in 0..2 {
        let ts = donor.current_timestamp_unix_s();
        donor
            .step_with_weather(Some(external_tick(ts, step)))
            .expect("donor external step");
    }
    let valid = donor
        .save_checkpoint()
        .expect("save valid external checkpoint");

    let mut target = Dwelling::from_config(config.clone()).expect("build target external dwelling");
    target
        .step_with_weather(Some(external_tick(start_ts, 0)))
        .expect("target step");
    let before = target.save_checkpoint().expect("save target baseline");

    let mut mismatched_timestamp = valid.clone();
    mismatched_timestamp.last_external_weather = Some(external_tick(start_ts + 901, 1));
    let mut non_finite = valid.clone();
    non_finite.last_external_weather = Some(WeatherTick::new(
        start_ts + 900,
        f64::NAN,
        0.55,
        80.0,
        60.0,
        20.0,
        2.5,
    ));
    let mut invalid_dew_point = valid.clone();
    invalid_dew_point.last_external_weather =
        Some(external_tick(start_ts + 900, 1).with_dew_point_c(40.0));
    let mut missing = valid.clone();
    missing.last_external_weather = None;
    let run_start_with_tick = Dwelling::from_config(config.clone()).expect("build run-start donor");
    let mut run_start_with_tick = run_start_with_tick
        .save_checkpoint()
        .expect("save run start");
    run_start_with_tick.last_external_weather = Some(external_tick(start_ts, 0));
    let mut stale_version = valid.clone();
    stale_version.format_version = 41;

    for (label, bad, expected, resume_only) in [
        (
            "mismatched timestamp",
            mismatched_timestamp,
            "timestamp",
            true,
        ),
        (
            "non-finite tick",
            non_finite,
            "last_external_weather",
            false,
        ),
        (
            "invalid dew point",
            invalid_dew_point,
            "last_external_weather",
            false,
        ),
        ("missing tick", missing, "last_external_weather", true),
        (
            "run-start tick",
            run_start_with_tick,
            "last_external_weather",
            true,
        ),
        ("v41 checkpoint", stale_version, "version mismatch", false),
    ] {
        let err = target
            .load_checkpoint(bad.clone())
            .expect_err("the invalid checkpoint must be rejected");
        assert!(
            err.to_string().contains(expected),
            "{label}: expected '{expected}' in {err}"
        );
        if !resume_only {
            let err = target
                .restore_building_state(&bad)
                .expect_err("building-state restore rejects physical or version corruption");
            assert!(
                err.to_string().contains(expected),
                "{label}: building-state restore expected '{expected}' in {err}"
            );
        }
        assert_eq!(
            target.save_checkpoint().expect("save after rejection"),
            before,
            "{label}: the rejected checkpoint must not mutate the dwelling"
        );
    }
}
