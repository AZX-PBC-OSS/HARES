use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, FixedOffset, TimeZone};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings, EnvironmentManager, SimClock};
use hares_input::hpxml::building::XmlNode;
use hares_input::hpxml::{Boundary, BoundaryType, Site, Window, Zone};
use hares_input::schedule::ColumnAggregation;
use hares_input::{
    DaylightSavingMode, DefaultsSource, InputSource, ScheduleColumn, ScheduleTimeSeries,
    ScheduleTimestampOrigin, WeatherDstDates, WeatherInput, WeatherMeta, WeatherTimeSeries,
};

fn offset_east(seconds: i32) -> FixedOffset {
    FixedOffset::east_opt(seconds).expect("valid offset")
}

fn offset_west(seconds: i32) -> FixedOffset {
    FixedOffset::west_opt(seconds).expect("valid offset")
}

fn minimal_building() -> hares_input::Building {
    let details_xml = XmlNode {
        name: "BuildingDetails".to_string(),
        attrs: HashMap::new(),
        text: String::new(),
        children: vec![XmlNode {
            name: "IndoorTemperature".to_string(),
            attrs: HashMap::new(),
            text: "21.0".to_string(),
            children: Vec::new(),
        }],
    };

    hares_input::Building {
        site: Site {
            elevation_m: None,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: Some(40.7128),
            longitude_deg: Some(-74.0060),
            utc_offset_h: None,
            dst_observed: None,
            dst_window: None,
        },
        zones: vec![Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(100.0),
            volume_m3: Some(244.0),
            attached_wall_ids: vec![],
            duct_systems: vec![],
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }],
        boundaries: vec![Boundary {
            exterior_override: None,
            id: "wall".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: Some(180.0),
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: vec![],
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Outdoor,
            material_layers: vec![],
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            framing_factor: None,
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }],
        windows: Vec::<Window>::new(),
        skylights: Vec::<Window>::new(),
        infiltration_ach50: None,
        infiltration_cfm50: None,
        infiltration_ach_natural: None,
        infiltration_cfm_natural: None,
        infiltration_ela_cm2: None,
        infiltration_constant_ach: Some(0.0),
        hvac_capacity_w: None,
        seer2: None,
        hspf2: None,
        water_heater_setpoint_c: None,
        heating_weekday_setpoints_c: None,
        heating_weekend_setpoints_c: None,
        cooling_weekday_setpoints_c: None,
        cooling_weekend_setpoints_c: None,
        battery_round_trip_efficiency: None,
        pv_tilt_deg: None,
        electric_panels: Vec::new(),
        conditioned_volume_m3: 400.0,
        ceiling_height_m: 2.5,
        infiltration_height_m: None,
        floors_above_grade: 1.0,
        has_flue_or_chimney: None,
        foundation_name: None,
        conditioned_foundation_merged: false,
        conditioned_garage_merged: false,
        residential_facility_type: None,
        temperature_capacitance_multiplier: 7.0,
        defrost_model_type: None,
        hvac_deadband_c: None,
        climate_zone_iecc: None,
        soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
        soil_volumetric_heat_capacity_j_m3_k: None,
        details_xml,
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
        unavailable_periods: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
    }
}

fn hourly_schedule(start: DateTime<FixedOffset>) -> ScheduleTimeSeries {
    let timestamps: Vec<DateTime<FixedOffset>> = (0..24)
        .map(|hour| start + Duration::hours(hour.into()))
        .collect();
    let values: Vec<f64> = (0..24).map(|hour| hour as f64).collect();
    let mut index = HashMap::new();
    index.insert("occupancy".to_string(), 0);
    ScheduleTimeSeries {
        timestamps: std::sync::Arc::new(timestamps),
        column_names: vec!["occupancy".to_string()],
        columns: vec![ScheduleColumn::from_values(values)],
        column_index: index,
        source_step_secs: 3600,
        column_aggregations: vec![ColumnAggregation::Mean],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    }
}

fn sequential_weather(start_temp_c: f64, rows: usize, timezone_offset_h: f64) -> WeatherTimeSeries {
    let seq = |base: f64| -> Vec<f64> { (0..rows).map(|idx| base + idx as f64).collect() };
    WeatherTimeSeries {
        meta: WeatherMeta {
            location: "DST regression".to_string(),
            latitude: 40.7128,
            longitude: -74.0060,
            timezone_offset_h,
            elevation_m: 10.0,
            wf_allows_leap_years: true,
            source_step_secs: 3600,
            record_label: hares_input::RecordLabel::IntervalEnd,
            stamp_convention: hares_input::StampConvention::Standard,
            data_period: hares_input::DataPeriod::complete_year(),
            has_embedded_location: true,
            station_wmo: None,
            dst_dates: WeatherDstDates::Absent,
            pressure_source: hares_input::PressureSource::Explicit,
            timezone_source: hares_input::WeatherTimezoneSource::Explicit,
        },
        design_conditions: None,
        stamps: Vec::new(),
        dry_bulb_c: seq(start_temp_c),
        dew_point_c: vec![0.0; rows],
        rel_humidity_pct: vec![50.0; rows],
        pressure_kpa: vec![101.325; rows],
        ghi_w_m2: vec![0.0; rows],
        dni_w_m2: vec![0.0; rows],
        dhi_w_m2: vec![0.0; rows],
        wind_speed_m_s: vec![1.0; rows],
        wind_dir_deg: vec![180.0; rows],
        opaque_sky_cover: vec![0.0; rows],
        horizontal_infrared_w_m2: vec![250.0; rows],
        sky_temp_c: vec![5.0; rows],
        ground_temp_c: vec![12.0; rows],
        liquid_precip_m: vec![0.0; rows],
        surface_albedo: None,
    }
}

fn schedule_value(env: &hares_types::EnvironmentState) -> f64 {
    env.domains
        .schedule
        .get()
        .and_then(|domain| domain.custom_payload.as_ref())
        .and_then(|payload| payload.first())
        .copied()
        .expect("schedule payload must exist")
}

/// Build a sunny-weather series so solar irradiance is non-zero at noon.
fn sunny_weather(rows: usize, lat: f64, lon: f64, timezone_offset_h: f64) -> WeatherTimeSeries {
    let mut w = sequential_weather(20.0, rows, timezone_offset_h);
    w.meta.latitude = lat;
    w.meta.longitude = lon;
    // Clear-sky-ish magnitudes for every hour; the solar-position model gates
    // actual surface irradiance by the sun's altitude, so what matters for the
    // regression is the GEOMETRY at the simulated wall-clock time.
    w.ghi_w_m2 = vec![900.0; rows];
    w.dni_w_m2 = vec![800.0; rows];
    w.dhi_w_m2 = vec![120.0; rows];
    w
}

/// Regression for the PV-underproduction / timezone bug.
///
/// When `start_time`'s UTC offset matches the site's resolved standard-time
/// offset (as `Dwelling::from_preparsed` now guarantees via the site-location
/// resolver), `solar_position` at LOCAL solar noon must place the sun HIGH in
/// the sky. The bug paired a naive `+00:00` offset with a far-west longitude,
/// so "noon" was computed as early-morning sun (~14° altitude) — collapsing PV
/// output. Here the building is at Birmingham, Alabama (lon ≈ -86.8, CST = -6h)
/// and the simulation starts at local noon on a summer day.
#[test]
fn local_noon_with_correct_offset_yields_high_solar_altitude() {
    let lat = 33.52;
    let lon = -86.81;
    let utc_offset_h = -6.0; // resolved CST for Alabama

    // Local wall-clock noon, stamped with the resolved standard-time offset —
    // exactly what from_preparsed produces after site-location resolution.
    let start = offset_west((-utc_offset_h * 3600.0) as i32)
        .with_ymd_and_hms(2024, 6, 21, 12, 0, 0)
        .single()
        .expect("valid local-noon start");

    let mut building = minimal_building();
    building.site.latitude_deg = Some(lat);
    building.site.longitude_deg = Some(lon);
    building.site.utc_offset_h = Some(utc_offset_h);

    let mut manager = EnvironmentManager::new(
        sunny_weather(24, lat, lon, utc_offset_h),
        hourly_schedule(start),
        &building,
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("manager");
    let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));

    let env = manager.update(&clock, &[]).unwrap();
    let altitude = env.weather.solar_altitude_deg;

    // At Birmingham on the summer solstice, solar noon altitude ≈ 90 - (33.5 -
    // 23.4) ≈ 80°. With the CORRECT offset the sun is high (>60°); the bug's
    // wrong +00:00 offset would yield ≈14° (early-morning sun).
    assert!(
        altitude > 60.0,
        "local-noon solar altitude with correct UTC offset must be high (sun overhead), \
         got {altitude:.1}° — a low value indicates the timezone/solar-geometry regression"
    );

    // And surfaces must receive substantial irradiance at this geometry. The
    // minimal building has only a south-facing VERTICAL wall (tilt 90°); with
    // the sun nearly overhead the AOI is large, so POA is naturally lower than
    // on a tilted panel — but it must be clearly non-collapsed (>150 W/m²),
    // unlike the early-morning-sun bug where the high-magnitude weather was
    // projected onto a near-horizon sun.
    let max_poa = env
        .weather
        .solar_irradiance
        .iter()
        .map(|s| s.direct_w_m2 + s.diffuse_w_m2 + s.reflected_w_m2)
        .fold(0.0_f64, f64::max);
    assert!(
        max_poa > 150.0,
        "plane-of-array irradiance at local noon must be substantial, got {max_poa:.0} W/m²"
    );
}

/// The mirror image: feeding the WRONG offset (naive +00:00, the pre-fix
/// behaviour) at this far-west longitude must produce a LOW solar altitude at
/// nominal "noon". This locks in WHY the offset must be resolved correctly.
#[test]
fn local_noon_with_wrong_utc_offset_yields_low_solar_altitude() {
    let lat = 33.52;
    let lon = -86.81;

    // Naive +00:00 — the buggy stamping the resolver now prevents.
    let start = offset_east(0)
        .with_ymd_and_hms(2024, 6, 21, 12, 0, 0)
        .single()
        .expect("valid start");

    let mut building = minimal_building();
    building.site.latitude_deg = Some(lat);
    building.site.longitude_deg = Some(lon);

    let mut manager = EnvironmentManager::new(
        sunny_weather(24, lat, lon, 0.0),
        hourly_schedule(start),
        &building,
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("manager");
    let clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));

    let env = manager.update(&clock, &[]).unwrap();
    let altitude = env.weather.solar_altitude_deg;

    // 12:00 UTC at lon -86.8 is ~6 AM local → sun barely above the horizon.
    assert!(
        altitude < 30.0,
        "12:00 UTC at lon -86.8° must be early-morning sun (low altitude), got {altitude:.1}°; \
         this is the geometry the resolver corrects by stamping the right offset"
    );
}

#[test]
fn fixed_offset_schedule_does_not_apply_dst_without_civil_timezone() {
    let start = offset_west(5 * 3600)
        .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
        .single()
        .expect("valid spring-forward start");
    let mut manager = EnvironmentManager::new(
        sequential_weather(20.0, 24, -5.0),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("manager");
    let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(4));

    let mut observed_schedule = Vec::new();
    let mut observed_weather = Vec::new();
    for _ in 0..4 {
        let env = manager.update(&clock, &[]).unwrap();
        observed_schedule.push(schedule_value(&env));
        observed_weather.push(env.weather.outdoor_temp_c);
        let _ = clock.next();
    }

    assert_eq!(
        observed_schedule,
        vec![0.0, 1.0, 2.0, 3.0],
        "without civil_timezone, schedule indexing must follow fixed-offset wall-clock hours"
    );
    assert_eq!(
        observed_weather,
        vec![20.0, 21.0, 22.0, 23.0],
        "weather indexing must advance sequentially by timestep"
    );
}

#[test]
fn spring_forward_civil_timezone_skips_schedule_hour_but_not_weather_hour() {
    let start = offset_west(5 * 3600)
        .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
        .single()
        .expect("valid spring-forward start");
    let mut manager = EnvironmentManager::new(
        sequential_weather(30.0, 24, -5.0),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        Some("America/New_York"),
    )
    .expect("manager");
    let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(5));

    let mut observed_schedule = Vec::new();
    let mut observed_weather = Vec::new();
    for _ in 0..5 {
        let env = manager.update(&clock, &[]).unwrap();
        observed_schedule.push(schedule_value(&env));
        observed_weather.push(env.weather.outdoor_temp_c);
        let _ = clock.next();
    }

    assert_eq!(
        observed_schedule,
        vec![0.0, 1.0, 3.0, 4.0, 5.0],
        "civil schedule indexing must skip the nonexistent 02:00 wall-clock hour on spring forward"
    );
    assert_eq!(
        observed_weather,
        vec![30.0, 31.0, 32.0, 33.0, 34.0],
        "weather indexing must remain sequential and physical across spring DST transition"
    );
}

#[test]
fn fall_back_civil_timezone_repeats_schedule_hour_but_not_weather_hour() {
    let start = offset_west(4 * 3600)
        .with_ymd_and_hms(2024, 11, 3, 0, 0, 0)
        .single()
        .expect("valid fall-back start");
    let mut manager = EnvironmentManager::new(
        sequential_weather(40.0, 24, -4.0),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        Some("America/New_York"),
    )
    .expect("manager");
    let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(5));

    let mut observed_schedule = Vec::new();
    let mut observed_weather = Vec::new();
    for _ in 0..5 {
        let env = manager.update(&clock, &[]).unwrap();
        observed_schedule.push(schedule_value(&env));
        observed_weather.push(env.weather.outdoor_temp_c);
        let _ = clock.next();
    }

    assert_eq!(
        observed_schedule,
        vec![0.0, 1.0, 1.0, 2.0, 3.0],
        "civil schedule indexing must repeat the 01:00 wall-clock hour on fall back"
    );
    assert_eq!(
        observed_weather,
        vec![40.0, 41.0, 42.0, 43.0, 44.0],
        "weather indexing must remain sequential and physical across fall DST transition"
    );
}

#[test]
fn invalid_civil_timezone_is_rejected() {
    let start = offset_east(0)
        .with_ymd_and_hms(2024, 1, 1, 0, 0, 0)
        .single()
        .expect("valid start");
    let err = EnvironmentManager::new(
        sequential_weather(0.0, 24, 0.0),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        Some("Mars/Olympus_Mons"),
    )
    .expect_err("invalid timezone must fail");

    assert!(
        matches!(
            err,
            hares_core::environment::EnvironmentManagerError::InvalidTimezone(ref name)
                if name == "Mars/Olympus_Mons"
        ),
        "expected InvalidTimezone for bad tz name, got {err:?}"
    );
}

mod simclock_civil_time_tests {
    use chrono::{Datelike, Duration, FixedOffset, TimeZone, Timelike};
    use chrono_tz::America::New_York;
    use hares_core::{DstRule, SimClock};

    /// Spring-forward: at step 23 starting from 2024-03-10 00:00 EST (-05:00),
    /// the fixed-offset clock says March 10 23:00 EST (ordinal0 = 69), but the
    /// civil time must be March 11 00:00 EDT (ordinal0 = 70).
    #[test]
    fn civil_time_skips_spring_forward_hour() {
        let start = FixedOffset::west_opt(5 * 3600)
            .expect("valid offset")
            .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
            .single()
            .expect("valid start");

        let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(24));
        clock.dst_rule = DstRule::Iana(New_York);

        // Step through to step 23 (= 23 hours elapsed).
        for _ in 0..23 {
            assert!(clock.next().is_some());
        }
        assert_eq!(clock.current_step(), 23);

        // Fixed-offset time at step 23: March 10 23:00 EST (ordinal0 = 69).
        let fixed = clock.current_time();
        assert_eq!(fixed.hour(), 23);
        assert_eq!(
            fixed.ordinal0(),
            69,
            "fixed-offset ordinal0 should be March 10 (day 69)"
        );

        // Civil time at step 23: March 11 00:00 EDT (ordinal0 = 70).
        let civil = clock.current_civil_time();
        assert_eq!(
            civil.hour(),
            0,
            "civil hour at step 23 must be 00:00 EDT, not 23:00 EST"
        );
        assert_eq!(
            civil.ordinal0(),
            70,
            "civil ordinal0 must be March 11 (day 70), not March 10 (day 69)"
        );
        // UTC instant is preserved: fixed-offset 23:00 EST = 04:00 UTC on March 11.
        // Civil 00:00 EDT = 04:00 UTC on March 11.
        let fixed_utc = fixed.naive_utc();
        let civil_utc = civil.naive_utc();
        assert_eq!(
            civil_utc, fixed_utc,
            "civil time must reference the same UTC instant as the fixed-offset clock"
        );
    }

    /// Fall-back: starting from 2024-11-03 00:00 EDT (-04:00), steps 1 and 2
    /// both map to civil hour 01:00, first as 01:00 EDT (before the transition)
    /// and then as 01:00 EST (after the transition). These are distinct UTC
    /// instants.
    #[test]
    fn civil_time_repeats_fall_back_hour() {
        let start = FixedOffset::west_opt(4 * 3600)
            .expect("valid offset")
            .with_ymd_and_hms(2024, 11, 3, 0, 0, 0)
            .single()
            .expect("valid start");

        let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(4));
        clock.dst_rule = DstRule::Iana(New_York);

        // Step 0: civil = 00:00 EDT.
        let civil0 = clock.current_civil_time();
        assert_eq!(civil0.hour(), 0);
        clock.next();

        // Step 1: civil = 01:00 EDT (first 01:00, before fall-back).
        let civil1 = clock.current_civil_time();
        assert_eq!(civil1.hour(), 1);
        let utc1 = civil1.naive_utc();
        clock.next();

        // Step 2: civil = 01:00 EST (second 01:00, after fall-back).
        let civil2 = clock.current_civil_time();
        assert_eq!(civil2.hour(), 1);
        let utc2 = civil2.naive_utc();

        assert_ne!(
            utc1, utc2,
            "fall-back repeated 01:00 hour must map to distinct UTC instants"
        );
        let diff_secs = (utc2 - utc1).num_seconds();
        assert!(
            diff_secs == 3600,
            "UTC gap between repeated 01:00 hours must be exactly 1 hour, got {diff_secs}s"
        );

        clock.next();
        // Step 3: civil = 02:00 EST.
        let civil3 = clock.current_civil_time();
        assert_eq!(civil3.hour(), 2);
    }

    /// An IANA zone transitions at its own 02:00 local wall clock: one second
    /// before the spring-forward the offset is zero, at 02:00 it is +3600.
    #[test]
    fn iana_spring_forward_transitions_at_two_am() {
        let rule = DstRule::Iana(New_York);
        let est = FixedOffset::west_opt(5 * 3600).expect("offset");
        let before = est
            .with_ymd_and_hms(2024, 3, 10, 1, 59, 59)
            .single()
            .expect("valid instant");
        let at = est
            .with_ymd_and_hms(2024, 3, 10, 2, 0, 0)
            .single()
            .expect("valid instant");
        assert_eq!(rule.offset_seconds_at(before), 0);
        assert_eq!(rule.offset_seconds_at(at), 3600);
    }

    /// IANA rules carry their own offset, including a 30-minute transition,
    /// rather than borrowing the fixed-date rule's whole hour.
    #[test]
    fn iana_half_hour_transition_preserves_the_zone_offset() {
        let rule = DstRule::Iana("Australia/Lord_Howe".parse().expect("a valid IANA zone"));
        let standard = FixedOffset::east_opt(10 * 3600 + 1800).expect("offset");
        let before = standard
            .with_ymd_and_hms(2024, 10, 6, 1, 59, 59)
            .single()
            .expect("valid instant");
        let at = standard
            .with_ymd_and_hms(2024, 10, 6, 2, 0, 0)
            .single()
            .expect("valid instant");

        assert_eq!(rule.offset_seconds_at(before), 0);
        assert_eq!(rule.offset_seconds_at(at), 1800);
        let civil = rule.civil_time(at);
        assert_eq!((civil.hour(), civil.minute()), (2, 30));
        assert_eq!(civil.timestamp(), at.timestamp());
    }

    /// A fixed-date window reproduces EnergyPlus's whole-day transition hours:
    /// the begin day's 00:00 LST reads civil 01:00, an active day's 23:00 LST
    /// reads the next day's civil 00:00, and the end day's 23:00 LST reads the
    /// next day's civil 00:00, which the next standard midnight repeats.
    #[test]
    fn fixed_date_window_transitions_match_energyplus_hours() {
        let window = hares_types::DstWindow::new(3, 10, 11, 3).expect("a valid window");
        let rule = DstRule::FixedDateWindow(window);
        let est = FixedOffset::west_opt(5 * 3600).expect("offset");

        // Begin day 2024-03-10 at 00:00 LST -> civil 01:00.
        let begin_midnight = est
            .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
            .single()
            .expect("valid instant");
        assert_eq!(rule.offset_seconds_at(begin_midnight), 3600);
        let begin_civil = rule.civil_time(begin_midnight);
        assert_eq!(begin_civil.hour(), 1);
        assert_eq!(begin_civil.day(), 10);

        // An active day at 23:00 LST -> the next day's civil 00:00.
        let active_late = est
            .with_ymd_and_hms(2024, 6, 1, 23, 0, 0)
            .single()
            .expect("valid instant");
        let active_civil = rule.civil_time(active_late);
        assert_eq!(active_civil.hour(), 0);
        assert_eq!(active_civil.day(), 2);
        assert_eq!(active_civil.month(), 6);

        // End day (Nov 3) at 23:00 LST -> the next day's civil 00:00.
        let end_late = est
            .with_ymd_and_hms(2024, 11, 3, 23, 0, 0)
            .single()
            .expect("valid instant");
        assert_eq!(rule.offset_seconds_at(end_late), 3600);
        let end_civil = rule.civil_time(end_late);
        assert_eq!(end_civil.day(), 4);
        assert_eq!(end_civil.hour(), 0);

        // The next standard midnight is not active: civil == standard 00:00.
        let next_midnight = est
            .with_ymd_and_hms(2024, 11, 4, 0, 0, 0)
            .single()
            .expect("valid instant");
        assert_eq!(rule.offset_seconds_at(next_midnight), 0);
        let next_civil = rule.civil_time(next_midnight);
        assert_eq!(next_civil.day(), 4);
        assert_eq!(next_civil.hour(), 0);
    }

    /// A window ending on December 31 reads a civil January 1 at 23:00 LST:
    /// the schedule ordinal wraps from day 366 to day 1.
    #[test]
    fn fixed_date_window_wraps_year_end_to_day_one() {
        let window = hares_types::DstWindow::new(3, 10, 12, 31).expect("a valid window");
        let rule = DstRule::FixedDateWindow(window);
        let est = FixedOffset::west_opt(5 * 3600).expect("offset");
        let dec31_late = est
            .with_ymd_and_hms(2024, 12, 31, 23, 0, 0)
            .single()
            .expect("valid instant");
        let civil = rule.civil_time(dec31_late);
        assert_eq!(civil.year(), 2025);
        assert_eq!(civil.month(), 1);
        assert_eq!(civil.day(), 1);
        assert_eq!(hares_types::schedule_day_ordinal(&civil), 1);
    }
}

/// The weather domain stays on local standard time across a spring-forward:
/// the day of year, solar geometry and water-mains temperature are identical
/// step for step with and without a daylight-saving rule. The legacy behaviour
/// shifted them to the civil ordinal.
#[test]
fn spring_forward_weather_stays_on_standard_time() {
    let start = offset_west(5 * 3600)
        .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
        .single()
        .expect("valid spring-forward start");
    let weather = sunny_weather(24, 40.7128, -74.0060, -5.0);

    let mut standard = EnvironmentManager::new(
        weather.clone(),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("standard manager");
    let mut civil = EnvironmentManager::new(
        weather,
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        Some("America/New_York"),
    )
    .expect("civil manager");

    let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(24));
    for step in 0..24 {
        let a = standard.update(&clock, &[]).unwrap();
        let b = civil.update(&clock, &[]).unwrap();
        assert_eq!(
            a.weather.day_of_year, 70.0,
            "step {step}: the standard-time ordinal is March 10"
        );
        assert_eq!(
            a.weather.day_of_year, b.weather.day_of_year,
            "step {step}: the day of year is standard-time invariant"
        );
        assert_eq!(
            a.weather.solar_altitude_deg, b.weather.solar_altitude_deg,
            "step {step}: solar altitude is standard-time invariant"
        );
        assert_eq!(
            a.weather.solar_azimuth_deg, b.weather.solar_azimuth_deg,
            "step {step}: solar azimuth is standard-time invariant"
        );
        assert_eq!(
            a.weather.mains_temp_c, b.weather.mains_temp_c,
            "step {step}: water-mains temperature is standard-time invariant"
        );
        assert!(
            !a.weather.solar_irradiance.is_empty(),
            "step {step}: the irradiance series is populated"
        );
        assert_eq!(
            a.weather.solar_irradiance, b.weather.solar_irradiance,
            "step {step}: Perez irradiance is standard-time invariant"
        );
        if clock.next().is_none() {
            break;
        }
    }
}

/// The same invariance at 15-minute resolution over the spring-forward day:
/// every step reads the standard-time ordinal even though the civil clock
/// crosses midnight four steps before the standard clock does.
#[test]
fn spring_forward_weather_stays_on_standard_time_at_15min_resolution() {
    let start = offset_west(5 * 3600)
        .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
        .single()
        .expect("valid spring-forward start");
    let weather = sunny_weather(96, 40.7128, -74.0060, -5.0);

    let mut standard = EnvironmentManager::new(
        weather.clone(),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(900),
        start,
        None,
    )
    .expect("standard manager");
    let mut civil = EnvironmentManager::new(
        weather,
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(900),
        start,
        Some("America/New_York"),
    )
    .expect("civil manager");

    let mut clock = SimClock::new(start, Duration::minutes(15), Duration::hours(24));
    for step in 0..96 {
        let a = standard.update(&clock, &[]).unwrap();
        let b = civil.update(&clock, &[]).unwrap();
        assert_eq!(
            a.weather.day_of_year, 70.0,
            "step {step}: every standard-time step of March 10 reads ordinal 70"
        );
        assert_eq!(
            a.weather.solar_altitude_deg, b.weather.solar_altitude_deg,
            "step {step}: solar altitude is standard-time invariant"
        );
        assert_eq!(
            a.weather.mains_temp_c, b.weather.mains_temp_c,
            "step {step}: water-mains temperature is standard-time invariant"
        );
        if step < 95 {
            clock.next();
        }
    }
}

/// The schedule domain shifts to the civil clock while the weather channels do
/// not: at the spring-forward boundary step the synthetic annual schedule reads
/// the civil hour (the next day's 00:00) while the weather keeps the standard
/// day's values.
#[test]
fn spring_forward_shifts_schedule_but_not_weather() {
    let start = offset_west(5 * 3600)
        .with_ymd_and_hms(2024, 3, 10, 0, 0, 0)
        .single()
        .expect("valid spring-forward start");
    let weather = sunny_weather(24, 40.7128, -74.0060, -5.0);

    let mut standard = EnvironmentManager::new(
        weather.clone(),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("standard manager");
    let mut civil = EnvironmentManager::new(
        weather,
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        Some("America/New_York"),
    )
    .expect("civil manager");

    let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(24));
    for _ in 0..23 {
        clock.next();
    }
    let standard_env = standard.update(&clock, &[]).unwrap();
    let civil_env = civil.update(&clock, &[]).unwrap();

    // Standard time at step 23 is 23:00, reading schedule hour 23.
    assert!(
        (schedule_value(&standard_env) - 23.0).abs() < 1e-6,
        "the standard run reads hour 23 at step 23"
    );
    // Civil time at step 23 is the next day's 00:00; the synthetic table's
    // annual cycle wraps, so the shifted read differs from the standard one.
    assert_ne!(
        schedule_value(&standard_env),
        schedule_value(&civil_env),
        "the civil run's schedule read must shift with the daylight-saving clock"
    );
    assert_eq!(
        civil_env.dst_offset_secs, 3600,
        "the civil run reports the daylight-saving offset"
    );
    assert_eq!(
        standard_env.dst_offset_secs, 0,
        "the standard run reports no offset"
    );
    assert_eq!(
        standard_env.weather.outdoor_temp_c, civil_env.weather.outdoor_temp_c,
        "the weather stays on standard time"
    );
}

// ---------------------------------------------------------------------------
// End-to-end Dwelling time-domain separation
// ---------------------------------------------------------------------------

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a_dir() -> PathBuf {
    repo_root().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn canonical_weather() -> PathBuf {
    repo_root().join("data/examples/USA_CO_Denver.epw")
}

/// A dwelling config over the given HPXML and weather, one summer or winter
/// day at hourly steps, warm-up disabled (the OCHRE fixtures' premise).
fn cz4a_config_paths(
    hpxml: PathBuf,
    weather: PathBuf,
    start: &str,
    daylight_saving: DaylightSavingMode,
) -> DwellingConfig {
    let mut sim_config = hares_input::SimulationConfig::from_toml(&format!(
        "start_time = \"{start}\"\nduration = 86400\ntime_res = 3600\nwarmup = \"disabled\""
    ))
    .expect("the sim config parses");
    sim_config.daylight_saving = daylight_saving;
    DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(cz4a_dir().join("schedule.csv"))),
        weather: WeatherInput::Path(weather),
        defaults: DefaultsSource::directory(repo_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    }
}

fn cz4a_config(start: &str, daylight_saving: DaylightSavingMode) -> DwellingConfig {
    cz4a_config_paths(
        cz4a_dir().join("building.xml"),
        canonical_weather(),
        start,
        daylight_saving,
    )
}

/// The schedule domain's whole per-step payload.
fn schedule_payload(env: &hares_types::EnvironmentState) -> Vec<f64> {
    env.domains
        .schedule
        .get()
        .and_then(|domain| domain.custom_payload.clone())
        .unwrap_or_default()
}

/// The HPXML with its `<TimeZone>` DST date extension stripped: the home
/// still declares `<DSTObserved>true</DSTObserved>` but names no window.
fn hpxml_without_dst_dates(dir: &tempfile::TempDir) -> PathBuf {
    let original =
        std::fs::read_to_string(cz4a_dir().join("building.xml")).expect("the fixture HPXML reads");
    let block = "        <extension>\n          <DSTBeginMonth dataSource='software'>3</DSTBeginMonth>\n          <DSTBeginDayOfMonth dataSource='software'>12</DSTBeginDayOfMonth>\n          <DSTEndMonth dataSource='software'>11</DSTEndMonth>\n          <DSTEndDayOfMonth dataSource='software'>5</DSTEndDayOfMonth>\n        </extension>\n";
    let stripped = original.replacen(block, "", 1);
    assert_ne!(
        original, stripped,
        "the fixture declares the DST date extension"
    );
    let path = dir.path().join("building.xml");
    std::fs::write(&path, stripped).expect("the stripped HPXML writes");
    path
}

/// The HPXML with `<DSTObserved>true</DSTObserved>` flipped to `false`.
fn hpxml_with_dst_observed_false(dir: &tempfile::TempDir) -> PathBuf {
    let original =
        std::fs::read_to_string(cz4a_dir().join("building.xml")).expect("the fixture HPXML reads");
    let flipped = original.replacen(
        "<DSTObserved dataSource='software'>true</DSTObserved>",
        "<DSTObserved dataSource='software'>false</DSTObserved>",
        1,
    );
    assert_ne!(original, flipped, "the fixture declares DSTObserved");
    let path = dir.path().join("building.xml");
    std::fs::write(&path, flipped).expect("the flipped HPXML writes");
    path
}

/// The fixture weather with its `HOLIDAYS/DAYLIGHT SAVINGS` header replaced
/// by `header` (a full header line).
fn weather_with_dst_header(dir: &tempfile::TempDir, header: &str) -> PathBuf {
    let original = std::fs::read_to_string(canonical_weather()).expect("the fixture weather reads");
    let replaced = original.replacen("HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0", header, 1);
    assert_ne!(original, replaced, "the fixture has the DST header");
    let path = dir.path().join("weather.epw");
    std::fs::write(&path, replaced).expect("the rewritten weather writes");
    path
}

/// The fixture weather with a named (non-numeric) daylight-saving rule in
/// the EPW header, which the parser keeps as `Unsupported`.
fn weather_with_named_dst_rule(dir: &tempfile::TempDir) -> PathBuf {
    weather_with_dst_header(
        dir,
        "HOLIDAYS/DAYLIGHT SAVINGS,No,2nd Sunday in March,1st Sunday in November,0",
    )
}

/// The fixture weather with a numeric `month/day` daylight-saving rule in the
/// EPW header, which the parser resolves to a fixed window.
fn weather_with_numeric_dst_rule(dir: &tempfile::TempDir) -> PathBuf {
    weather_with_dst_header(dir, "HOLIDAYS/DAYLIGHT SAVINGS,No,6/1,6/2,0")
}

/// A DST-observing home's civil schedules shift by the daylight-saving hour
/// through the real `Dwelling` entry point, while the weather domain stays on
/// local standard time.
#[test]
fn dst_observing_dwelling_shifts_civil_schedules_and_keeps_standard_time() {
    let start = "2024-06-01T00:00:00-07:00";
    let mut observing = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Hpxml))
        .expect("the DST-observing dwelling builds");
    let mut off = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Off))
        .expect("the standard-time dwelling builds");

    let mut observing_schedule = Vec::new();
    let mut off_schedule = Vec::new();
    for step in 0..24 {
        observing.step().expect("the observing run steps");
        off.step().expect("the standard run steps");
        let a = observing.latest_env();
        let b = off.latest_env();

        assert_eq!(
            a.dst_offset_secs, 3600,
            "step {step}: the home observes DST"
        );
        assert_eq!(b.dst_offset_secs, 0, "step {step}: the off run is standard");
        assert_eq!(
            a.current_time, b.current_time,
            "step {step}: both runs share the standard-time clock"
        );
        assert_eq!(
            a.civil_time().naive_local(),
            b.civil_time().naive_local() + Duration::hours(1),
            "step {step}: the civil clock leads standard time by one hour"
        );
        assert_eq!(
            a.weather.outdoor_temp_c, b.weather.outdoor_temp_c,
            "step {step}: weather is standard-time invariant"
        );
        assert_eq!(
            a.weather.day_of_year, b.weather.day_of_year,
            "step {step}: the day of year is standard-time invariant"
        );
        assert_eq!(
            a.weather.solar_altitude_deg, b.weather.solar_altitude_deg,
            "step {step}: solar geometry is standard-time invariant"
        );
        assert_eq!(
            a.weather.mains_temp_c, b.weather.mains_temp_c,
            "step {step}: water-mains temperature is standard-time invariant"
        );

        observing_schedule.push(schedule_payload(a));
        off_schedule.push(schedule_payload(b));
    }
    assert!(
        !observing_schedule.is_empty() && !observing_schedule[0].is_empty(),
        "the fixture publishes synthetic schedule payloads"
    );
    assert_eq!(
        observing_schedule[..23],
        off_schedule[1..],
        "every synthetic CSV column must read the standard run's next-hour row"
    );
    assert_ne!(
        observing_schedule, off_schedule,
        "the DST-observing home's civil schedules must shift with the clock"
    );
}

/// RL clock observations stay on local standard time even while schedule
/// consumers read the civil clock.
#[test]
fn rl_clock_fields_stay_on_standard_time_during_dst() {
    let start = "2024-06-01T00:00:00-07:00";
    let mut observing = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Hpxml))
        .expect("the DST-observing dwelling builds");
    let mut standard = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Off))
        .expect("the standard-time dwelling builds");
    observing.step().expect("the observing run steps");
    standard.step().expect("the standard run steps");

    let fields = ["clock_hour", "clock_day", "time_sin", "time_cos"];
    let observing_values = observing
        .observation_vec(&fields)
        .expect("the observing RL clock reads");
    let standard_values = standard
        .observation_vec(&fields)
        .expect("the standard RL clock reads");
    assert_eq!(observing.latest_env().dst_offset_secs, 3600);
    assert_eq!(observing_values, standard_values);
    assert_eq!(
        observing_values,
        vec![0.0, 153.0, 0.0, 1.0],
        "midnight standard time is hour 0 on June 1's ordinal, not civil 01:00"
    );
}

/// Outside the daylight-saving window the observing and off runs read the
/// same standard-time schedules: the rule only shifts while it is active.
#[test]
fn standard_time_window_shifts_no_schedules() {
    let start = "2024-01-15T00:00:00-07:00";
    let mut observing = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Hpxml))
        .expect("the DST-observing dwelling builds");
    let mut off = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Off))
        .expect("the standard-time dwelling builds");

    let mut observing_schedule = Vec::new();
    let mut off_schedule = Vec::new();
    for _ in 0..24 {
        observing.step().expect("the observing run steps");
        off.step().expect("the standard run steps");
        assert_eq!(
            observing.latest_env().dst_offset_secs,
            0,
            "January is outside the daylight-saving window"
        );
        observing_schedule.extend(schedule_payload(observing.latest_env()));
        off_schedule.extend(schedule_payload(off.latest_env()));
    }
    assert_eq!(
        observing_schedule, off_schedule,
        "standard time reads the same schedules whatever the rule"
    );
}

/// Initial conditions read the same civil thermostat profile as runtime steps:
/// at 05:00 LST on the DST begin date, civil 06:00 selects the 71 F setpoint
/// rather than the standard-hour 65 F setback.
#[test]
fn initial_conditioned_temperature_uses_the_civil_thermostat_hour() {
    let start = "2024-03-12T05:00:00-07:00";
    let mut observing_config = cz4a_config(start, DaylightSavingMode::Hpxml);
    observing_config.settings.sim_config.setpoint_deadband_c = Some(0.0);
    let observing =
        Dwelling::from_config(observing_config).expect("the DST-observing dwelling builds");
    let mut standard_config = cz4a_config(start, DaylightSavingMode::Off);
    standard_config.settings.sim_config.setpoint_deadband_c = Some(0.0);
    let standard =
        Dwelling::from_config(standard_config).expect("the standard-time dwelling builds");

    assert_eq!(observing.latest_env().dst_offset_secs, 3600);
    assert_eq!(standard.latest_env().dst_offset_secs, 0);
    assert_eq!(observing.latest_env().weather.outdoor_temp_c, -1.1);
    assert!(
        (observing.latest_env().zones[0].temperature_c - (71.0_f64 - 32.0) * 5.0 / 9.0).abs()
            < 1e-12,
        "the initial zone must use civil 06:00's 71 F setpoint, got {} C",
        observing.latest_env().zones[0].temperature_c
    );
    assert!(
        (standard.latest_env().zones[0].temperature_c - (65.0_f64 - 32.0) * 5.0 / 9.0).abs()
            < 1e-12,
        "the standard run must use 05:00's 65 F setpoint, got {} C",
        standard.latest_env().zones[0].temperature_c
    );
}

/// A home declaring `<DSTObserved>false</DSTObserved>` runs on local standard
/// time even in summer: the declaration is the model's own opt-out.
#[test]
fn dst_observed_false_home_runs_standard_time_in_summer() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = hpxml_with_dst_observed_false(&dir);
    let mut dwelling = Dwelling::from_config(cz4a_config_paths(
        hpxml,
        canonical_weather(),
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    ))
    .expect("the DSTObserved=false dwelling builds");

    for step in 0..24 {
        dwelling.step().expect("the run steps");
        assert_eq!(
            dwelling.latest_env().dst_offset_secs,
            0,
            "step {step}: a DSTObserved=false home runs on standard time"
        );
    }
}

/// An explicit `civil_timezone` wins over the HPXML declaration: the home's
/// `<DSTObserved>false</DSTObserved>` is overridden by the IANA zone, whose
/// summer offset is +3600.
#[test]
fn explicit_civil_timezone_takes_precedence_over_hpxml_dst() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = hpxml_with_dst_observed_false(&dir);
    let mut config = cz4a_config_paths(
        hpxml,
        canonical_weather(),
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    );
    config.settings.sim_config.civil_timezone = Some("America/Denver".to_string());
    let mut dwelling = Dwelling::from_config(config).expect("the civil-timezone dwelling builds");

    dwelling.step().expect("the run steps");
    assert_eq!(
        dwelling.latest_env().dst_offset_secs,
        3600,
        "an explicit civil timezone supplies the IANA rule whatever the HPXML says"
    );
}

/// A home that declares `<DSTObserved>true</DSTObserved>` without its own
/// dates and whose weather header names an unresolvable rule fails closed
/// rather than silently substituting the US default window.
#[test]
fn unresolvable_weather_dst_rule_fails_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = hpxml_without_dst_dates(&dir);
    let weather = weather_with_named_dst_rule(&dir);
    let err = match Dwelling::from_config(cz4a_config_paths(
        hpxml,
        weather,
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    )) {
        Ok(_) => panic!("an unresolvable weather DST rule must fail closed"),
        Err(err) => err,
    };
    let message = err.to_string();
    assert!(
        message.contains("DSTObserved") || message.contains("daylight"),
        "the error names the DST declaration and the unresolvable rule: {message}"
    );
}

/// Explicit HPXML dates take precedence over the weather fallback, so an
/// unsupported EPW rule does not reject a home that never reads that rule.
#[test]
fn explicit_hpxml_dst_window_bypasses_an_unresolvable_weather_rule() {
    let dir = tempfile::tempdir().expect("temp dir");
    let weather = weather_with_named_dst_rule(&dir);
    let mut dwelling = Dwelling::from_config(cz4a_config_paths(
        cz4a_dir().join("building.xml"),
        weather,
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    ))
    .expect("explicit HPXML dates make the weather fallback unnecessary");

    dwelling.step().expect("the run steps");
    assert_eq!(dwelling.latest_env().dst_offset_secs, 3600);
}

/// The first equipment telemetry value under `key`, if any equipment writes it.
fn equipment_telemetry_value(dwelling: &Dwelling, key: &str) -> Option<f64> {
    dwelling
        .equipment()
        .iter()
        .find_map(|equipment| equipment.telemetry().get(key))
}

/// A DST-observing home's HPXML `DailyProfile` thermostat shifts with the
/// civil clock: the setpoint the civil clock reads at hour `i` is the
/// standard clock's setpoint at hour `i + 1`.
#[test]
fn dst_observing_dwelling_shifts_the_daily_profile_thermostat() {
    let start = "2024-06-01T00:00:00-07:00";
    let mut observing = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Hpxml))
        .expect("the DST-observing dwelling builds");
    let mut off = Dwelling::from_config(cz4a_config(start, DaylightSavingMode::Off))
        .expect("the standard-time dwelling builds");

    let key = hares_types::telemetry_keys::SCHEDULE_HEATING_SETPOINT_C;
    let mut observing_setpoints = Vec::new();
    let mut off_setpoints = Vec::new();
    for step in 0..24 {
        observing.step().expect("the observing run steps");
        off.step().expect("the standard run steps");
        observing_setpoints.push(
            equipment_telemetry_value(&observing, key)
                .unwrap_or_else(|| panic!("step {step}: the heating setpoint telemetry")),
        );
        off_setpoints.push(
            equipment_telemetry_value(&off, key)
                .unwrap_or_else(|| panic!("step {step}: the heating setpoint telemetry")),
        );
    }

    for step in 0..23 {
        assert_eq!(
            observing_setpoints[step],
            off_setpoints[step + 1],
            "step {step}: the daily profile's setpoint must shift with the civil clock"
        );
    }
    assert_ne!(
        observing_setpoints, off_setpoints,
        "the thermostat sequence must differ between the civil and standard runs"
    );
}

/// With neither HPXML nor EPW dates, the resolver applies the US default
/// window rather than disabling DST or inventing a weather-dependent rule.
#[test]
fn dst_observed_home_falls_back_to_the_us_default_window() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = hpxml_without_dst_dates(&dir);
    let mut dwelling = Dwelling::from_config(cz4a_config_paths(
        hpxml,
        canonical_weather(),
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    ))
    .expect("the US-default dwelling builds");

    dwelling.step().expect("the run steps");
    assert_eq!(dwelling.latest_env().dst_offset_secs, 3600);
}

/// A home declaring `<DSTObserved>true</DSTObserved>` without its own dates
/// falls back to a numeric weather-header window when the EPW carries one.
#[test]
fn dst_observed_home_falls_back_to_a_numeric_weather_window() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = hpxml_without_dst_dates(&dir);
    let weather = weather_with_numeric_dst_rule(&dir);
    let mut inside = Dwelling::from_config(cz4a_config_paths(
        hpxml.clone(),
        weather.clone(),
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    ))
    .expect("the numeric weather window builds");
    inside.step().expect("the run steps");
    assert_eq!(
        inside.latest_env().dst_offset_secs,
        3600,
        "June 1 is inside the weather header's 6/1..6/2 window"
    );

    let mut outside = Dwelling::from_config(cz4a_config_paths(
        hpxml,
        weather,
        "2024-06-03T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    ))
    .expect("the run outside the numeric weather window builds");
    outside.step().expect("the run steps");
    assert_eq!(
        outside.latest_env().dst_offset_secs,
        0,
        "June 3 is outside 6/1..6/2 but inside the US default, so this proves \
         the weather window rather than the default supplied the rule"
    );
}

/// The off mode takes precedence over the HPXML declaration and never needs
/// the unsupported weather fallback that the default mode must reject.
#[test]
fn daylight_saving_off_bypasses_an_unresolvable_weather_rule() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml = hpxml_without_dst_dates(&dir);
    let weather = weather_with_named_dst_rule(&dir);
    let mut dwelling = Dwelling::from_config(cz4a_config_paths(
        hpxml,
        weather,
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Off,
    ))
    .expect("off mode does not resolve the weather fallback");

    dwelling.step().expect("the run steps");
    assert_eq!(dwelling.latest_env().dst_offset_secs, 0);
}

/// A generated partial-year table covers the final civil read through the real
/// dwelling path instead of wrapping that read to January.
#[test]
fn generated_schedule_tail_covers_the_final_dst_step() {
    let start = "2024-06-01T00:00:00-07:00";
    let mut observing_config = cz4a_config(start, DaylightSavingMode::Hpxml);
    observing_config.schedule = None;
    observing_config.settings.sim_config.schedule_diversity = hares_input::ScheduleDiversity::Off;
    let mut standard_config = cz4a_config(start, DaylightSavingMode::Off);
    standard_config.schedule = None;
    standard_config.settings.sim_config.schedule_diversity = hares_input::ScheduleDiversity::Off;
    let mut observing =
        Dwelling::from_config(observing_config).expect("the generated DST dwelling builds");
    let mut standard =
        Dwelling::from_config(standard_config).expect("the generated standard dwelling builds");
    let mut observing_rows = Vec::new();
    let mut standard_rows = Vec::new();

    for _ in 0..24 {
        observing.step().expect("the observing run steps");
        standard.step().expect("the standard run steps");
        observing_rows.push(observing.latest_env().schedule_row.expect("row"));
        standard_rows.push(standard.latest_env().schedule_row.expect("row"));
    }

    assert_eq!(observing_rows[0], standard_rows[0] + 1);
    assert_eq!(standard_rows[23], 151 * 24 + 23);
    assert_eq!(
        observing_rows[23],
        152 * 24,
        "the final standard step at June 1 23:00 reads civil June 2 00:00, \
         whose tail row must exist rather than wrapping to row zero"
    );

    let mut reference_config = cz4a_config("2024-06-02T00:00:00-07:00", DaylightSavingMode::Off);
    reference_config.schedule = None;
    // Diversity is span-dependent, so disable it to compare the same calendar
    // row's deterministic values across the one-day and 24-hour runs.
    reference_config.settings.sim_config.schedule_diversity = hares_input::ScheduleDiversity::Off;
    reference_config.settings.sim_config.duration = Duration::hours(1);
    let mut reference =
        Dwelling::from_config(reference_config).expect("the June 2 reference dwelling builds");
    reference.step().expect("the reference run steps");
    let observing_payload = schedule_payload(observing.latest_env());
    let reference_payload = schedule_payload(reference.latest_env());
    // The first 11 columns are the generated annual profiles. Later columns
    // are injected equipment sources with independent stochastic state.
    assert_eq!(
        observing_payload[..11],
        reference_payload[..11],
        "the tail row must carry June 2's generated values, not January's"
    );
}

/// Rebuilding for a checkpoint restore carries the fixed-date rule into the
/// environment as well as the clock, so post-restore rows match the continuous
/// run across civil midnight.
#[test]
fn checkpoint_resume_keeps_fixed_date_dst_rule_and_schedule_rows() {
    let mut config = cz4a_config("2024-03-12T22:00:00-07:00", DaylightSavingMode::Hpxml);
    config.settings.sim_config.duration = Duration::hours(4);
    let mut continuous = Dwelling::from_config(config.clone()).expect("continuous dwelling");
    let continuous_steps: Vec<_> = (0..4)
        .map(|_| {
            continuous.step().expect("continuous step");
            let env = continuous.latest_env();
            (env.dst_offset_secs, env.schedule_row, schedule_payload(env))
        })
        .collect();

    let mut interrupted = Dwelling::from_config(config.clone()).expect("interrupted dwelling");
    interrupted.step().expect("pre-checkpoint step");
    let checkpoint = interrupted.save_checkpoint().expect("checkpoint saves");
    let mut resumed = Dwelling::from_config(config).expect("restore target dwelling");
    resumed
        .load_checkpoint(checkpoint)
        .expect("checkpoint loads");

    for expected in continuous_steps.iter().skip(1) {
        resumed.step().expect("post-restore step");
        let env = resumed.latest_env();
        let actual = (env.dst_offset_secs, env.schedule_row, schedule_payload(env));
        assert_eq!(&actual, expected);
    }
}

/// Build the same generated calendar row under a standard-time reference run.
/// The seed and building identity match the IANA run, so its diversified
/// profiles must survive any tail regeneration.
fn generated_april1_reference_payload(seed: u64) -> Vec<f64> {
    let mut config = cz4a_config("2024-04-01T01:00:00Z", DaylightSavingMode::Off);
    config.schedule = None;
    config.settings.sim_config.duration = Duration::hours(1);
    config.settings.sim_config.master_seed = seed;
    config.settings.sim_config.schedule_diversity = hares_input::ScheduleDiversity::On;
    config.settings.sim_config.site_location.utc_offset_h = Some(0.0);
    let mut dwelling = Dwelling::from_config(config).expect("the reference dwelling builds");
    dwelling.step().expect("the reference run steps");
    schedule_payload(dwelling.latest_env())
}

/// An explicit IANA rule can move the final generated-schedule read by more
/// than the fixed HPXML rule's one hour; the table must still cover that read.
#[test]
fn generated_schedule_tail_covers_a_two_hour_iana_offset() {
    let mut config = cz4a_config("2024-03-31T00:00:00Z", DaylightSavingMode::Hpxml);
    config.schedule = None;
    config.settings.sim_config.schedule_diversity = hares_input::ScheduleDiversity::On;
    config.settings.sim_config.civil_timezone = Some("Antarctica/Troll".to_string());
    config.settings.sim_config.site_location.utc_offset_h = Some(0.0);
    let mut dwelling = Dwelling::from_config(config.clone()).expect("the IANA dwelling builds");

    for _ in 0..24 {
        dwelling.step().expect("the IANA run steps");
    }

    assert_eq!(dwelling.latest_env().dst_offset_secs, 7200);
    let civil = dwelling.latest_env().civil_time();
    let expected_row = (hares_types::schedule_day_ordinal(&civil) as usize - 1) * 24 + 1;
    assert_eq!(
        dwelling.latest_env().schedule_row,
        Some(expected_row),
        "March 31 23:00 standard time is April 1 01:00 in this zone; \
         the final read must not wrap to January"
    );
    let expected_payload = generated_april1_reference_payload(0);
    assert_eq!(
        schedule_payload(dwelling.latest_env())[..11],
        expected_payload[..11],
        "tail regeneration must retain the diversified profile values"
    );

    let blueprint =
        hares_core::DwellingBlueprint::from_config(config).expect("the seeded blueprint builds");
    let mut seeded = blueprint
        .build_with_seed(7)
        .expect("the seeded dwelling builds");
    for _ in 0..24 {
        seeded.step().expect("the seeded run steps");
    }
    assert_eq!(
        seeded.latest_env().schedule_row,
        Some(expected_row),
        "seeded regeneration must preserve the IANA coverage tail"
    );
    let expected_seeded_payload = generated_april1_reference_payload(7);
    assert_eq!(
        schedule_payload(seeded.latest_env())[..11],
        expected_seeded_payload[..11],
        "seeded tail regeneration must retain the new seed's diversified values"
    );
}

fn hpxml_with_utc_offset(dir: &tempfile::TempDir, name: &str, offset: &str) -> PathBuf {
    let original =
        std::fs::read_to_string(cz4a_dir().join("building.xml")).expect("the fixture HPXML reads");
    let modified = original.replacen(
        "<UTCOffset dataSource='software'>-7.0</UTCOffset>",
        &format!("<UTCOffset dataSource='software'>{offset}</UTCOffset>"),
        1,
    );
    assert_ne!(original, modified, "the fixture declares the UTC offset");
    let path = dir.path().join(name);
    std::fs::write(&path, modified).expect("the modified HPXML writes");
    path
}

/// External HPXML site UTC offsets outside the physical [-14, 14] h range fail
/// closed during dwelling construction instead of reaching `civil_time` and
/// panicking when an active fixed-date DST shift pushes the offset past 24 h.
#[test]
fn out_of_range_hpxml_utc_offset_with_dst_fails_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    for bad_offset in ["23.5", "14.5", "-14.5"] {
        let hpxml = hpxml_with_utc_offset(&dir, &format!("bldg_{bad_offset}.xml"), bad_offset);
        let config = cz4a_config_paths(
            hpxml,
            canonical_weather(),
            "2024-06-01T00:00:00-07:00",
            DaylightSavingMode::Hpxml,
        );
        let err = Dwelling::from_config(config)
            .err()
            .unwrap_or_else(|| panic!("UTC offset {bad_offset} h must fail closed"));
        assert!(
            err.to_string().contains(bad_offset),
            "error for {bad_offset} h must name the invalid value, got: {err}"
        );
    }
}

/// Physical boundary UTC offsets (-14.0 h and +14.0 h) build and step cleanly
/// under an active fixed-date DST window without panicking.
#[test]
fn boundary_hpxml_utc_offsets_succeed_under_active_dst() {
    let dir = tempfile::tempdir().expect("temp dir");
    for (offset_str, expected_civil_offset_secs) in [("-14.0", -13 * 3600), ("14.0", 15 * 3600)] {
        let hpxml = hpxml_with_utc_offset(&dir, &format!("bldg_{offset_str}.xml"), offset_str);
        let mut config = cz4a_config_paths(
            hpxml,
            canonical_weather(),
            "2024-06-01T00:00:00-07:00",
            DaylightSavingMode::Hpxml,
        );
        config.settings.sim_config.duration = Duration::hours(1);
        let mut dwelling = Dwelling::from_config(config)
            .unwrap_or_else(|err| panic!("valid boundary offset {offset_str} h failed: {err}"));
        dwelling
            .step()
            .unwrap_or_else(|err| panic!("step failed at boundary offset {offset_str} h: {err}"));
        let env = dwelling.latest_env();
        assert_eq!(env.dst_offset_secs, 3600);
        assert_eq!(
            env.civil_time().offset().local_minus_utc(),
            expected_civil_offset_secs
        );
    }
}

/// An out-of-range EPW LOCATION timezone offset fails closed during dwelling
/// construction when the HPXML omits `<UTCOffset>`.
#[test]
fn out_of_range_epw_timezone_offset_fails_closed() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_raw =
        std::fs::read_to_string(cz4a_dir().join("building.xml")).expect("the fixture HPXML reads");
    let hpxml_no_utc =
        hpxml_raw.replacen("<UTCOffset dataSource='software'>-7.0</UTCOffset>", "", 1);
    assert_ne!(hpxml_raw, hpxml_no_utc);
    let hpxml = dir.path().join("building_no_utc.xml");
    std::fs::write(&hpxml, hpxml_no_utc).expect("write HPXML");

    let epw_raw = std::fs::read_to_string(canonical_weather()).expect("the fixture EPW reads");
    let mut lines = epw_raw.lines();
    let header = lines.next().expect("EPW LOCATION line");
    let mut fields: Vec<&str> = header.split(',').collect();
    fields[8] = "23.5";
    let mut modified_epw = fields.join(",");
    for line in lines {
        modified_epw.push('\n');
        modified_epw.push_str(line);
    }
    let weather = dir.path().join("weather_bad_tz.epw");
    std::fs::write(&weather, modified_epw).expect("write EPW");

    let config = cz4a_config_paths(
        hpxml,
        weather,
        "2024-06-01T00:00:00-07:00",
        DaylightSavingMode::Hpxml,
    );
    let err = Dwelling::from_config(config)
        .err()
        .expect("out-of-range EPW timezone offset must fail closed");
    assert!(
        err.to_string().contains("23.5"),
        "error must name the invalid EPW timezone offset, got: {err}"
    );
}

/// Direct `EnvironmentManager` callers passing a base offset whose fixed-date
/// DST shift leaves `(-86_400, 86_400)` receive `InvalidCivilOffset` instead
/// of panicking inside `DstRule::civil_time`.
#[test]
fn environment_manager_rejects_base_offset_overflowing_under_fixed_date_dst() {
    let start = offset_east(84_600)
        .with_ymd_and_hms(2024, 6, 1, 0, 0, 0)
        .single()
        .expect("valid +23:30 start");
    let err = EnvironmentManager::new_with_options(
        sequential_weather(0.0, 24, 0.0),
        hourly_schedule(start),
        &minimal_building(),
        StdDuration::from_secs(3600),
        start,
        hares_core::EnvironmentInitOptions {
            dst_rule: hares_core::DstRule::FixedDateWindow(hares_types::DstWindow::US_DEFAULT),
            ..hares_core::EnvironmentInitOptions::default()
        },
    )
    .expect_err("+23:30 with fixed-date DST must return InvalidCivilOffset");

    assert!(
        matches!(
            err,
            hares_core::environment::EnvironmentManagerError::InvalidCivilOffset {
                base_offset_secs: 84_600,
                shifted_offset_secs: 88_200,
            }
        ),
        "expected InvalidCivilOffset(84_600 -> 88_200), got {err:?}"
    );
}

/// A partial `[simulation.site_location]` override that omits `utc_offset_h`
/// must let the site-location resolver fall through to coordinate timezone
/// lookup rather than locking generated weather metadata to UTC-0.
#[test]
fn partial_site_override_generated_weather_resolves_utc_offset_by_timezone_lookup() {
    let toml = r#"building_id = 1
[simulation]
start_time = "2023-07-21T12:00:00-06:00"
time_res = 3600
duration = 3600
warmup = "disabled"
[simulation.site_location]
latitude_deg = 33.52
longitude_deg = -86.81
elevation_m = 180.0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("partial-site-override.toml");
    std::fs::write(&path, toml).expect("write temp TOML");
    let mut dwelling =
        Dwelling::from_toml_config(&path).expect("partial site override fixture builds");
    let site = dwelling.resolved_model().site;
    assert_eq!(
        site.utc_offset_h, -6.0,
        "partial site override must resolve UTC offset via coordinate timezone lookup"
    );
    assert_eq!(
        site.utc_offset_source,
        hares_input::FieldSource::TimezoneLookup,
        "omitted utc_offset_h must come from TimezoneLookup, not synthetic UTC-0"
    );
    dwelling.step().expect("step succeeds");
    let env = dwelling.latest_env();
    assert!(
        env.weather.solar_altitude_deg > 60.0,
        "expected near-noon solar altitude at local noon (-6) for lon -86.81, got {}",
        env.weather.solar_altitude_deg
    );
    assert!(
        env.weather.ghi_w_m2 > 700.0,
        "expected clear-sky noon GHI at local noon, got {}",
        env.weather.ghi_w_m2
    );
}

/// A fractional explicit offset still uses the same local standard-time solar
/// clock when converting local noon crosses the preceding UTC date.
#[test]
fn fractional_generated_weather_timezone_aligns_local_noon_across_utc_date() {
    let toml = r#"building_id = 1
[simulation]
start_time = "2023-07-21T12:00:00+12:45"
time_res = 3600
duration = 3600
warmup = "disabled"
[simulation.site_location]
latitude_deg = 33.52
longitude_deg = -168.75
elevation_m = 0.0
utc_offset_h = 12.75
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("fractional-offset-local-noon.toml");
    std::fs::write(&path, toml).expect("write temp TOML");
    let mut dwelling =
        Dwelling::from_toml_config(&path).expect("fractional-offset generated fixture builds");
    assert_eq!(
        dwelling.resolved_model().site.utc_offset_source,
        hares_input::FieldSource::CallerOverride
    );
    dwelling.step().expect("step succeeds");
    let env = dwelling.latest_env();
    assert!(
        env.weather.solar_altitude_deg > 60.0,
        "expected near-noon solar altitude at local noon (+12:45), got {}",
        env.weather.solar_altitude_deg
    );
    assert!(
        env.weather.ghi_w_m2 > 700.0,
        "expected clear-sky noon GHI after the UTC-date crossing, got {}",
        env.weather.ghi_w_m2
    );
}

/// Generated clear-sky irradiance rows are addressed by local standard hour
/// and must align with the solved solar position at non-UTC offsets.
#[test]
fn declared_generated_weather_timezone_aligns_irradiance_with_solar_position() {
    let toml = r#"building_id = 1
[simulation]
start_time = "2023-07-21T12:00:00-06:00"
time_res = 3600
duration = 3600
warmup = "disabled"
[simulation.site_location]
latitude_deg = 33.52
longitude_deg = -86.81
elevation_m = 180.0
utc_offset_h = -6.0
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[infiltration]
ach = 0.5
[schedule]
occupancy = 0.0
occupants_present = false
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("non-utc-local-noon.toml");
    std::fs::write(&path, toml).expect("write temp TOML");
    let mut dwelling = Dwelling::from_toml_config(&path).expect("non-UTC generated fixture builds");
    dwelling.step().expect("step succeeds");
    let env = dwelling.latest_env();
    assert!(
        env.weather.solar_altitude_deg > 60.0,
        "expected near-noon solar altitude at local noon (-6) for lon -86.81, got {}",
        env.weather.solar_altitude_deg
    );
    assert!(
        env.weather.ghi_w_m2 > 700.0,
        "expected clear-sky noon GHI at local noon, got {}",
        env.weather.ghi_w_m2
    );
}
