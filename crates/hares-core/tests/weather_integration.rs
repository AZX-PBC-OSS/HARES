//! Full-pipeline weather integration tests.
//!
//! Verifies the complete chain: synthetic WeatherTimeSeries → resample →
//! EnvironmentManager → update() → WeatherState with derived psychrometrics
//! and per-surface irradiance.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, FixedOffset, TimeZone, Timelike};
use hares_core::dwelling::{Dwelling, DwellingConfig, DwellingSettings};
use hares_core::{
    EnvironmentInitOptions, EnvironmentManager, SimClock, SimulationConfig, SimulationEngine,
};
use hares_input::hpxml::building::XmlNode;
use hares_input::hpxml::{Boundary, BoundaryType, Site, Window, Zone};
use hares_input::schedule::ColumnAggregation;
use hares_input::{
    AnnualClimateSummary, DefaultsSource, ExternalWeatherConfig, InputSource, ParsedWeather,
    ResampledWeather, ScheduleColumn, ScheduleTimeSeries, ScheduleTimestampOrigin, SiteLocation,
    SkyTempModel, Warmup, WeatherDstDates, WeatherInput, WeatherMeta, WeatherTick,
    WeatherTimeSeries,
};

mod common;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

use denver_offset::denver_offset;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Timestamp for a given hour on 2024-07-15 in Denver local time.
fn ts(hour: u32) -> DateTime<FixedOffset> {
    denver_offset()
        .with_ymd_and_hms(2024, 7, 15, hour, 0, 0)
        .single()
        .expect("time")
}

/// Build a 24-hour synthetic weather series with physically realistic values.
fn synthetic_weather() -> WeatherTimeSeries {
    let n = 24;
    let mut dry_bulb_c = Vec::with_capacity(n);
    let mut dew_point_c = Vec::with_capacity(n);
    let mut rel_humidity_pct = Vec::with_capacity(n);
    let mut pressure_kpa = Vec::with_capacity(n);
    let mut ghi = Vec::with_capacity(n);
    let mut dni = Vec::with_capacity(n);
    let mut dhi = Vec::with_capacity(n);
    let mut wind_speed = Vec::with_capacity(n);
    let mut wind_dir = Vec::with_capacity(n);
    let mut opaque_sky = Vec::with_capacity(n);
    let mut h_ir = Vec::with_capacity(n);
    let mut sky_temp = Vec::with_capacity(n);
    let mut ground_temp = Vec::with_capacity(n);
    let mut precip = Vec::with_capacity(n);

    for h in 0..n {
        let hour = h as f64;

        // Temperature sinusoid: min 5°C at hour 5, max 25°C at hour 15.
        let t = 15.0 + 10.0 * ((hour - 15.0) * std::f64::consts::PI / 10.0).cos();
        dry_bulb_c.push(t);

        // Constant dew point 4°C (always below dry bulb min of 5.0°C at h=5
        // where cos((5-15)*pi/10) = cos(-pi) = -1, so t=5).
        dew_point_c.push(4.0);

        // Approximate RH from dew point (rough Magnus formula)
        let rh = 100.0 * (17.27 * 4.0 / (237.3 + 4.0) - 17.27 * t / (237.3 + t)).exp();
        rel_humidity_pct.push(rh.clamp(5.0, 100.0));

        pressure_kpa.push(101.325);

        // GHI bell curve: 0 at night, peak 800 at solar noon (~hour 13 local for Denver summer).
        let solar_noon = 13.0;
        let day_half = 7.0; // sunrise ~6, sunset ~20
        let solar_angle = (hour - solar_noon) / day_half * std::f64::consts::PI;
        let ghi_val = if solar_angle.abs() < std::f64::consts::FRAC_PI_2 {
            800.0 * solar_angle.cos().max(0.0)
        } else {
            0.0
        };
        ghi.push(ghi_val);
        // DNI/DHI split assumes cos(zenith)=1, non-physical but exercises the
        // pipeline end-to-end. The Perez model handles it correctly regardless.
        dni.push(ghi_val * 0.7);
        dhi.push(ghi_val * 0.3);

        wind_speed.push(3.0);
        wind_dir.push(180.0);
        opaque_sky.push(3.0);
        h_ir.push(300.0);
        sky_temp.push(0.0);
        ground_temp.push(10.0);

        // F-2: non-zero precipitation at hour 10
        if h == 10 {
            precip.push(0.005);
        } else {
            precip.push(0.0);
        }
    }

    WeatherTimeSeries {
        meta: WeatherMeta {
            location: "Synthetic-Denver".to_string(),
            latitude: 40.0,
            longitude: -105.0,
            timezone_offset_h: -7.0,
            elevation_m: 1609.0,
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
        dry_bulb_c,
        dew_point_c,
        rel_humidity_pct,
        pressure_kpa,
        ghi_w_m2: ghi,
        dni_w_m2: dni,
        dhi_w_m2: dhi,
        wind_speed_m_s: wind_speed,
        wind_dir_deg: wind_dir,
        opaque_sky_cover: opaque_sky,
        horizontal_infrared_w_m2: h_ir,
        sky_temp_c: sky_temp,
        ground_temp_c: ground_temp,
        liquid_precip_m: precip,
        surface_albedo: None,
    }
}

/// Build a minimal 24-hour schedule (1 column, constant value).
fn minimal_schedule() -> ScheduleTimeSeries {
    let n = 24;
    let timestamps: Vec<DateTime<FixedOffset>> = (0..n).map(|h| ts(h as u32)).collect();
    let mut index = HashMap::new();
    index.insert("occupancy".to_string(), 0);
    ScheduleTimeSeries {
        timestamps: Arc::new(timestamps),
        column_names: vec!["occupancy".to_string()],
        columns: vec![ScheduleColumn::from_values(vec![1.0; n])],
        column_index: index,
        source_step_secs: 3600,
        column_aggregations: vec![ColumnAggregation::Mean],
        timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
        column_lifecycle: Default::default(),
    }
}

/// Build a minimal Building with south and north walls for solar surface testing.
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
            latitude_deg: Some(40.0),
            longitude_deg: Some(-105.0),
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
        boundaries: vec![
            Boundary {
                exterior_override: None,
                id: "south-wall".to_string(),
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
            },
            Boundary {
                exterior_override: None,
                id: "north-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(0.0),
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
            },
        ],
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
        unavailable_periods: Vec::new(),
        details_xml,
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
    }
}

/// Helper: assert that a float is finite (not NaN or Inf).
fn assert_finite(val: f64, name: &str, step: u64) {
    assert!(
        val.is_finite(),
        "step {step}: {name} is not finite (got {val})"
    );
}

// ---------------------------------------------------------------------------
// Test 1: Full pipeline synthetic weather
// ---------------------------------------------------------------------------

#[test]
fn full_pipeline_synthetic_weather() {
    let weather = synthetic_weather();
    let schedule = minimal_schedule();
    let building = minimal_building();

    // EPW convention: start at hour 0:30 (midpoint of first hour-ending record).
    let start = ts(0) + Duration::minutes(30);
    let time_res = StdDuration::from_secs(300); // 5-minute steps (factor 12)
    let total_steps = 288u64; // 24h * 12 steps/h

    let mut mgr = EnvironmentManager::new(weather, schedule, &building, time_res, start, None)
        .expect("EnvironmentManager::new failed");

    let mut clock = SimClock::new(start, Duration::seconds(300), Duration::hours(24));

    let mut total_rainfall = 0.0_f64;
    let mut prev_temp: Option<f64> = None;
    let mut prev_enthalpy: Option<f64> = None;
    let mut ground_min = f64::INFINITY;
    let mut ground_max = f64::NEG_INFINITY;
    let mut air_min = f64::INFINITY;
    let mut air_max = f64::NEG_INFINITY;

    for _ in 0..total_steps {
        let env = mgr.update(&clock, &[]).unwrap();
        let w = &env.weather;
        let step = clock.current_step();

        // Temperature in reasonable range
        assert_finite(w.outdoor_temp_c, "outdoor_temp_c", step);
        assert!(
            (-10.0..=35.0).contains(&w.outdoor_temp_c),
            "step {step}: outdoor_temp_c={} out of [-10, 35]",
            w.outdoor_temp_c
        );

        // Humidity ratio non-negative
        assert!(
            w.outdoor_humidity_ratio >= 0.0,
            "step {step}: humidity_ratio={} < 0",
            w.outdoor_humidity_ratio
        );

        // F-1: Wet bulb strictly below dry bulb, and bounded below
        assert!(
            w.outdoor_wet_bulb_c < w.outdoor_temp_c - 0.1,
            "step {step}: wet_bulb={} >= dry_bulb={} - 0.1",
            w.outdoor_wet_bulb_c,
            w.outdoor_temp_c
        );
        assert!(
            w.outdoor_wet_bulb_c > -10.0,
            "step {step}: wet_bulb={} below -10 lower bound",
            w.outdoor_wet_bulb_c
        );

        // Enthalpy finite
        assert_finite(w.outdoor_enthalpy_j_kg, "outdoor_enthalpy_j_kg", step);

        // F-12: Enthalpy > 0 for T > 0°C (all test temps are > 0)
        assert!(
            w.outdoor_enthalpy_j_kg > 0.0,
            "step {step}: enthalpy={} <= 0 but temp={} > 0°C",
            w.outdoor_enthalpy_j_kg,
            w.outdoor_temp_c
        );

        // Humidity ratio positive (from merged psychrometric_chain_consistent, F-11)
        assert!(
            w.outdoor_humidity_ratio > 0.0,
            "step {step}: humidity_ratio={} <= 0",
            w.outdoor_humidity_ratio
        );

        // Pressure in range
        assert!(
            (95.0..=110.0).contains(&w.pressure_kpa),
            "step {step}: pressure_kpa={} out of [95, 110]",
            w.pressure_kpa
        );

        // Solar components non-negative
        assert!(w.ghi_w_m2 >= -0.01, "step {step}: ghi={} < 0", w.ghi_w_m2);
        assert!(w.dni_w_m2 >= -0.01, "step {step}: dni={} < 0", w.dni_w_m2);
        assert!(w.dhi_w_m2 >= -0.01, "step {step}: dhi={} < 0", w.dhi_w_m2);

        // F-3: GHI >= DHI
        assert!(
            w.ghi_w_m2 >= w.dhi_w_m2 - 0.01,
            "step {step}: ghi={} < dhi={}",
            w.ghi_w_m2,
            w.dhi_w_m2
        );

        // F-4: Solar-altitude-based night check
        if w.solar_altitude_deg <= 0.0 {
            for surf in &w.solar_irradiance {
                let total = surf.direct_w_m2 + surf.diffuse_w_m2 + surf.reflected_w_m2;
                assert!(
                    total < 5.0,
                    "step {step}: night but surface {} irradiance {total}",
                    surf.surface_id,
                );
            }
        }

        // Per-surface irradiance components non-negative
        for si in &w.solar_irradiance {
            assert!(
                si.direct_w_m2 >= -0.01,
                "step {step}: surface {} direct={} < 0",
                si.surface_id,
                si.direct_w_m2
            );
            assert!(
                si.diffuse_w_m2 >= -0.01,
                "step {step}: surface {} diffuse={} < 0",
                si.surface_id,
                si.diffuse_w_m2
            );
            assert!(
                si.reflected_w_m2 >= -0.01,
                "step {step}: surface {} reflected={} < 0",
                si.surface_id,
                si.reflected_w_m2
            );
        }

        // F-8: Mains water temperature (tightened to [5, 25])
        assert_finite(w.mains_temp_c, "mains_temp_c", step);
        assert!(
            (5.0..=25.0).contains(&w.mains_temp_c),
            "step {step}: mains_temp_c={} out of [5, 25]",
            w.mains_temp_c
        );

        // Ground temperature
        assert_finite(w.ground_temp_c, "ground_temp_c", step);

        // Ground albedo in [0, 1]
        assert!(
            (0.0..=1.0).contains(&w.ground_albedo),
            "step {step}: ground_albedo={} out of [0, 1]",
            w.ground_albedo
        );

        // Rainfall non-negative
        assert!(
            w.rainfall_m >= 0.0,
            "step {step}: rainfall_m={} < 0",
            w.rainfall_m
        );

        // No NaN/Inf in any field
        assert_finite(w.wind_speed_m_s, "wind_speed_m_s", step);
        assert_finite(w.sky_temp_c, "sky_temp_c", step);
        assert_finite(w.solar_altitude_deg, "solar_altitude_deg", step);

        // F-5: Enthalpy increases with temperature
        if let (Some(pt), Some(pe)) = (prev_temp, prev_enthalpy)
            && w.outdoor_temp_c > pt + 0.5
        {
            assert!(
                w.outdoor_enthalpy_j_kg > pe,
                "step {step}: temp increased by {:.2}°C but enthalpy did not increase \
                     (prev_enthalpy={pe}, cur_enthalpy={})",
                w.outdoor_temp_c - pt,
                w.outdoor_enthalpy_j_kg
            );
        }
        prev_temp = Some(w.outdoor_temp_c);
        prev_enthalpy = Some(w.outdoor_enthalpy_j_kg);

        // Accumulate for post-loop assertions
        total_rainfall += w.rainfall_m;
        ground_min = ground_min.min(w.ground_temp_c);
        ground_max = ground_max.max(w.ground_temp_c);
        air_min = air_min.min(w.outdoor_temp_c);
        air_max = air_max.max(w.outdoor_temp_c);

        let _ = clock.next();
    }

    // F-2: Total precipitation equals 0.005 (single hour 10 event, distributed across steps)
    assert!(
        (total_rainfall - 0.005).abs() < 1e-10,
        "total rainfall={total_rainfall}, expected 0.005"
    );

    // F-9: Ground temp varies less than air temp
    let ground_range = ground_max - ground_min;
    let air_range = air_max - air_min;
    assert!(
        ground_range < air_range,
        "ground temp range ({ground_range:.2}) >= air temp range ({air_range:.2})"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Solar irradiance physical bounds
// ---------------------------------------------------------------------------

#[test]
fn solar_irradiance_physical_bounds() {
    let weather = synthetic_weather();
    let schedule = minimal_schedule();
    let building = minimal_building();

    let start = ts(0) + Duration::minutes(30);
    let time_res = StdDuration::from_secs(300);
    let total_steps = 288u64;

    let mut mgr = EnvironmentManager::new(weather, schedule, &building, time_res, start, None)
        .expect("EnvironmentManager::new failed");

    let mut clock = SimClock::new(start, Duration::seconds(300), Duration::hours(24));

    for _ in 0..total_steps {
        let env = mgr.update(&clock, &[]).unwrap();
        let w = &env.weather;
        let step = clock.current_step();

        let is_daytime = w.ghi_w_m2 > 1.0;

        // F-3: GHI >= DHI
        assert!(
            w.ghi_w_m2 >= w.dhi_w_m2 - 0.01,
            "step {step}: ghi={} < dhi={}",
            w.ghi_w_m2,
            w.dhi_w_m2
        );

        // F-4: Solar-altitude-based night check
        if w.solar_altitude_deg <= 0.0 {
            for surf in &w.solar_irradiance {
                let total = surf.direct_w_m2 + surf.diffuse_w_m2 + surf.reflected_w_m2;
                assert!(
                    total < 5.0,
                    "step {step}: night but surface {} irradiance {total}",
                    surf.surface_id,
                );
            }
        }

        if is_daytime {
            // Per-surface total <= extraterrestrial upper bound (1400 W/m²).
            for si in &w.solar_irradiance {
                let total = si.direct_w_m2 + si.diffuse_w_m2 + si.reflected_w_m2;
                assert!(
                    total <= 1400.0,
                    "step {step}: surface {} total irradiance {total} > 1400 W/m²",
                    si.surface_id
                );
                assert!(si.direct_w_m2 >= -0.01, "step {step}: direct < 0");
                assert!(si.diffuse_w_m2 >= -0.01, "step {step}: diffuse < 0");
                assert!(si.reflected_w_m2 >= -0.01, "step {step}: reflected < 0");
            }
        } else {
            // Nighttime: all solar components should be zero or very small.
            for si in &w.solar_irradiance {
                let total = si.direct_w_m2 + si.diffuse_w_m2 + si.reflected_w_m2;
                assert!(
                    total < 5.0,
                    "step {step}: surface {} nighttime total irradiance {total} > 5 W/m²",
                    si.surface_id
                );
            }
        }

        let _ = clock.next();
    }
}

// ---------------------------------------------------------------------------
// Ticket 026: leap-year weather row indexing
// ---------------------------------------------------------------------------

/// `compute_annual_offset` previously hardcoded 365 days, causing leap-year
/// (8784-row) weather files to mis-index rows after February 28.
/// Regression: verifies the fix correctly resolves Dec 31 to row 8760.
#[test]
fn leap_year_dec31_reads_correct_weather_row() {
    let n = 8784usize;
    let seq: Vec<f64> = (0..n).map(|i| i as f64 * 0.005).collect();

    let weather = WeatherTimeSeries {
        meta: WeatherMeta {
            location: "Leap regression".to_string(),
            latitude: 40.0,
            longitude: -105.0,
            timezone_offset_h: 0.0,
            elevation_m: 0.0,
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
        dry_bulb_c: seq.clone(),
        dew_point_c: vec![0.0; n],
        rel_humidity_pct: vec![50.0; n],
        pressure_kpa: vec![101.325; n],
        ghi_w_m2: vec![0.0; n],
        dni_w_m2: vec![0.0; n],
        dhi_w_m2: vec![0.0; n],
        wind_speed_m_s: vec![1.0; n],
        wind_dir_deg: vec![180.0; n],
        opaque_sky_cover: vec![0.0; n],
        horizontal_infrared_w_m2: vec![250.0; n],
        sky_temp_c: vec![0.0; n],
        ground_temp_c: vec![10.0; n],
        liquid_precip_m: vec![0.0; n],
        surface_albedo: None,
    };

    let schedule = {
        let mut index = HashMap::new();
        index.insert("occupancy".to_string(), 0);
        ScheduleTimeSeries {
            timestamps: Arc::new(
                (0..n)
                    .map(|h| {
                        FixedOffset::east_opt(0)
                            .unwrap()
                            .with_ymd_and_hms(2020, 1, 1, 0, 0, 0)
                            .unwrap()
                            + Duration::hours(h as i64)
                    })
                    .collect(),
            ),
            column_names: vec!["occupancy".to_string()],
            columns: vec![ScheduleColumn::from_values(vec![1.0; n])],
            column_index: index,
            source_step_secs: 3600,
            column_aggregations: vec![ColumnAggregation::Mean],
            timestamp_origin: ScheduleTimestampOrigin::SyntheticAnnual,
            column_lifecycle: Default::default(),
        }
    };

    let building = {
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
                latitude_deg: Some(40.0),
                longitude_deg: Some(-105.0),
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
            unavailable_periods: Vec::new(),
            details_xml,
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    };

    let start = FixedOffset::east_opt(0)
        .unwrap()
        .with_ymd_and_hms(2020, 12, 31, 0, 0, 0)
        .unwrap();

    let mut mgr = EnvironmentManager::new(
        weather,
        schedule,
        &building,
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("EnvironmentManager::new failed");

    let mut clock = SimClock::new(start, Duration::hours(1), Duration::hours(1));
    let env = mgr.update(&clock, &[]).unwrap();
    let observed = env.weather.outdoor_temp_c;

    let expected = 8760.0 * 0.005;
    assert_eq!(
        observed, expected,
        "leap-year Dec 31 should read row 8760 (dry_bulb={expected}) \
         but got {observed}; the 365-day modulus bug causes row 0 (dry_bulb=0.0)"
    );

    let _ = clock.next();
}

// ---------------------------------------------------------------------------
// Test 3: Resampled weather produces smooth environment
// ---------------------------------------------------------------------------

#[test]
fn resampled_weather_produces_smooth_environment() {
    let weather = synthetic_weather();
    let schedule = minimal_schedule();
    let building = minimal_building();

    let start = ts(0);
    // 60-second resolution (factor 60 from 3600s source)
    let time_res = StdDuration::from_secs(60);
    let total_steps = 1440u64; // 24h * 60 steps/h

    // 24-hour synthetic series: endpoints do not match (h0=15°C, h23≈6.9°C);
    // the temperature fields' cyclic PCHIP still smooths the interior steps.
    let mut mgr = EnvironmentManager::new_with_options(
        weather,
        schedule,
        &building,
        time_res,
        start,
        EnvironmentInitOptions::default(),
    )
    .expect("EnvironmentManager::new_with_options failed");

    let mut clock = SimClock::new(start, Duration::seconds(60), Duration::hours(24));

    let mut prev_temp: Option<f64> = None;

    for _ in 0..total_steps {
        let env = mgr.update(&clock, &[]).unwrap();
        let w = &env.weather;
        let step = clock.current_step();

        // No NaN/Inf
        assert_finite(w.outdoor_temp_c, "outdoor_temp_c", step);
        assert_finite(w.outdoor_humidity_ratio, "humidity_ratio", step);
        assert_finite(w.outdoor_wet_bulb_c, "wet_bulb_c", step);
        assert_finite(w.outdoor_enthalpy_j_kg, "enthalpy_j_kg", step);
        assert_finite(w.pressure_kpa, "pressure_kpa", step);
        assert_finite(w.ghi_w_m2, "ghi_w_m2", step);
        assert_finite(w.dni_w_m2, "dni_w_m2", step);
        assert_finite(w.dhi_w_m2, "dhi_w_m2", step);
        assert_finite(w.wind_speed_m_s, "wind_speed_m_s", step);
        assert_finite(w.sky_temp_c, "sky_temp_c", step);
        assert_finite(w.ground_temp_c, "ground_temp_c", step);
        assert_finite(w.mains_temp_c, "mains_temp_c", step);

        // Smoothness: no jagged interpolation. The temperature fields' one
        // method is cyclic PCHIP (the resampling-override machinery is
        // gone), whose wrap segment over this 24-point synthetic day
        // measures a 0.2022°C maximum step-to-step jump; the bound stays an
        // order-of-magnitude guard against a broken interpolant.
        if let Some(prev) = prev_temp {
            let diff = (w.outdoor_temp_c - prev).abs();
            assert!(
                diff < 0.25,
                "step {step}: temp jump of {diff:.3}°C (prev={prev:.2}, cur={:.2})",
                w.outdoor_temp_c
            );
        }
        prev_temp = Some(w.outdoor_temp_c);

        let _ = clock.next();
    }
}

// ---------------------------------------------------------------------------
// Regression tests: ticket 033 — missing surface azimuth silent default
// ---------------------------------------------------------------------------
//
// `wall_missing_azimuth_constructs_with_warning` verifies that an exterior
// wall with `azimuth_deg: None` constructs successfully with a
// `tracing::warn!` instead of silently substituting 180°. HPXML does not
// require `<Azimuth>` on walls, so rejecting valid inputs with `Err` would
// be too strict. A warning makes the data gap detectable without blocking
// simulation.
// `roof_missing_azimuth_constructs_successfully` verifies that roofs
// with missing azimuth are accepted (HPXML permits it for hip/flat roofs)
// with a `tracing::warn!`.

/// A wall boundary with `azimuth_deg: None` should allow
/// `EnvironmentManager::new` to succeed (with a warning), because
/// HPXML does not require `<Azimuth>` on walls — it is optional.
/// A `tracing::warn!` makes the data gap detectable without
/// blocking simulation.
#[test]
fn wall_missing_azimuth_constructs_with_warning() {
    let weather = synthetic_weather();
    let schedule = minimal_schedule();

    let details_xml = hares_input::hpxml::building::XmlNode {
        name: "BuildingDetails".to_string(),
        attrs: std::collections::HashMap::new(),
        text: String::new(),
        children: vec![],
    };
    let building = hares_input::Building {
        site: Site {
            elevation_m: None,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: Some(40.0),
            longitude_deg: Some(-105.0),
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
        // azimuth_deg is None — exterior wall with unknown orientation.
        // Valid HPXML: wall azimuth is optional.
        boundaries: vec![Boundary {
            exterior_override: None,
            id: "wall-no-azimuth".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: None,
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
        unavailable_periods: Vec::new(),
        details_xml,
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
    };

    let start = ts(0);
    EnvironmentManager::new(
        weather,
        schedule,
        &building,
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect(
        "wall with no azimuth must construct successfully (HPXML does not require wall azimuth)",
    );
}

/// A roof boundary with `azimuth_deg: None` should allow
/// `EnvironmentManager::new` to succeed (with a warning), because hip and
/// flat roofs have no single orientation.
///
/// This test should pass both before and after the fix: with current code
/// the silent-default path accepts it, and after the fix the roof-exemption
/// path explicitly permits it.
#[test]
fn roof_missing_azimuth_constructs_successfully() {
    let weather = synthetic_weather();
    let schedule = minimal_schedule();

    let details_xml = hares_input::hpxml::building::XmlNode {
        name: "BuildingDetails".to_string(),
        attrs: std::collections::HashMap::new(),
        text: String::new(),
        children: vec![],
    };
    let building = hares_input::Building {
        site: Site {
            elevation_m: None,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: Some(40.0),
            longitude_deg: Some(-105.0),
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
        // Roof with no azimuth: valid HPXML for hip/flat roofs.
        boundaries: vec![Boundary {
            exterior_override: None,
            id: "hip-roof-no-azimuth".to_string(),
            boundary_type: BoundaryType::Roof,
            area_m2: 80.0,
            azimuth_deg: None,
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
            tilt_deg: Some(30.0),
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
        unavailable_periods: Vec::new(),
        details_xml,
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
    };

    let start = ts(0);
    EnvironmentManager::new(
        weather,
        schedule,
        &building,
        StdDuration::from_secs(3600),
        start,
        None,
    )
    .expect("roof with no azimuth must construct successfully");
}

/// A window boundary with `azimuth_deg: None` must return
/// `Err(EnvironmentManagerError::MissingAzimuth)` because HPXML requires
/// `<Azimuth>` on all windows/skylights for correct solar gain computation.
/// This is the only code path where `build_surface_geometry` returns `Err`
/// — every other surface type with a missing azimuth receives a warning and
/// falls back to 180°.
#[test]
fn window_missing_azimuth_returns_error() {
    let weather = synthetic_weather();
    let schedule = minimal_schedule();

    let details_xml = hares_input::hpxml::building::XmlNode {
        name: "BuildingDetails".to_string(),
        attrs: std::collections::HashMap::new(),
        text: String::new(),
        children: vec![],
    };
    let building = hares_input::Building {
        site: Site {
            elevation_m: None,
            site_type: None,
            shielding_of_home: None,
            latitude_deg: Some(40.0),
            longitude_deg: Some(-105.0),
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
            id: "window-no-azimuth".to_string(),
            boundary_type: BoundaryType::Window,
            area_m2: 4.0,
            azimuth_deg: None,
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
        unavailable_periods: Vec::new(),
        details_xml,
        parse_warnings: Vec::new(),
        eri_calculation_version: None,
        ventilation_flow_schedule_col: None,
        ventilation_flow_schedule_values: Vec::new(),
        doorways: Vec::new(),
        space_manual_j_inputs: Vec::new(),
        building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
        occupancy_bindings: Vec::new(),
        has_zone_manifest: false,
        ventilation_flow_schedule_combination:
            hares_envelope::ScheduledVentilationCombination::Quadrature,
    };

    let start = ts(0);
    let result = EnvironmentManager::new(
        weather,
        schedule,
        &building,
        StdDuration::from_secs(3600),
        start,
        None,
    );

    match result {
        Err(hares_core::environment::EnvironmentManagerError::MissingAzimuth {
            boundary_idx: 0,
            surface_type,
        }) => {
            assert_eq!(surface_type, "Window");
        }
        Ok(_) => {
            panic!(
                "window with azimuth_deg: None must return MissingAzimuth error, \
                 got Ok"
            );
        }
        Err(other) => {
            panic!(
                "window with azimuth_deg: None must return MissingAzimuth error, \
                 got {other:?}"
            );
        }
    }
}

/// Compare every weather scalar and irradiance slot on bits between a lazy
/// hourly-block manager and a manager whose series was eagerly resampled at
/// the same step, across an IANA spring-forward transition and every
/// resolution through 1 s.
#[test]
fn lazy_and_eager_environment_updates_match_bitwise_across_resolutions_and_dst() {
    let start = DateTime::parse_from_rfc3339("2024-03-10T01:30:00-07:00")
        .expect("valid DST transition start");
    for step_secs in [900i64, 300, 60, 1] {
        let source = synthetic_weather();
        let eager_series = source
            .resample(
                step_secs as u32,
                hares_input::FirstHour::Hour24,
                start.naive_local(),
                hares_input::WeatherYear::Typical,
            )
            .expect("the eager resample succeeds");
        let mut schedule = minimal_schedule();
        schedule.columns[0] =
            ScheduleColumn::from_values((0..24).map(|hour| (hour as f64) / 24.0).collect());
        let building = minimal_building();
        let mut lazy = EnvironmentManager::new(
            source,
            schedule.clone(),
            &building,
            StdDuration::from_secs(step_secs as u64),
            start,
            Some("America/Denver"),
        )
        .expect("the lazy manager builds");
        let mut eager = EnvironmentManager::new(
            eager_series,
            schedule,
            &building,
            StdDuration::from_secs(step_secs as u64),
            start,
            Some("America/Denver"),
        )
        .expect("the eager manager builds");
        let mut clock = SimClock::new(start, Duration::seconds(step_secs), Duration::hours(2));
        let steps = 2 * 3600 / step_secs;
        let mut saw_dst = false;
        for step in 0..steps {
            let lazy_env = lazy.update(&clock, &[]).expect("lazy update");
            let eager_env = eager.update(&clock, &[]).expect("eager update");
            saw_dst |= lazy_env.dst_offset_secs != 0;
            assert_eq!(
                lazy_env.dst_offset_secs, eager_env.dst_offset_secs,
                "step {step}: dst offset"
            );
            common::assert_weather_bitwise_equal(
                &lazy_env.weather,
                &eager_env.weather,
                &format!("step {step} at {step_secs} s"),
            );
            let lazy_payload = lazy_env
                .domains
                .schedule
                .get()
                .expect("the schedule payload")
                .custom_payload
                .clone()
                .expect("schedule payload exists");
            let eager_payload = eager_env
                .domains
                .schedule
                .get()
                .expect("the schedule payload")
                .custom_payload
                .clone()
                .expect("schedule payload exists");
            assert_eq!(
                lazy_payload, eager_payload,
                "step {step}: schedule payload at {step_secs} s"
            );
            clock.next();
        }
        assert!(
            saw_dst,
            "the run crossed the IANA spring-forward transition"
        );
    }
}

// ---------------------------------------------------------------------------
// File-free external weather and one-shot WeatherTick stepping
// ---------------------------------------------------------------------------

fn project_root_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn cz4a_fixture() -> std::path::PathBuf {
    project_root_path().join("tests/fixtures/parity/cz4a_ashp_hpwh")
}

fn canonical_weather() -> std::path::PathBuf {
    project_root_path().join("data/examples/USA_CO_Denver.epw")
}

fn resstock_fixture() -> std::path::PathBuf {
    project_root_path().join("tests/fixtures/resstock/2025.1/bldg0176227")
}

fn simulation_config(
    start_time: DateTime<FixedOffset>,
    time_res: Duration,
    duration: Duration,
    warmup: Warmup,
) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::Off,
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time,
        duration,
        time_res,
        reports: Vec::new(),
        diagnostics: false,
        metrics: false,
        output_chunk_size: 1024,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: hares_input::SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: hares_input::FirstHour::Hour24,
        weather_year: hares_input::WeatherYear::Typical,
        warmup,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

fn fixture_site(hpxml: &std::path::Path, weather: &std::path::Path) -> SiteLocation {
    let building = hares_input::parse_hpxml(hpxml).expect("the HPXML parses");
    let weather = hares_input::parse_weather(weather).expect("the weather parses");
    hares_input::resolve_site_location(
        &building.site,
        &weather.meta,
        &hares_input::SiteLocationOverride::default(),
    )
}

fn climate_summary_from_grid(
    grid: &ResampledWeather,
    series: &WeatherTimeSeries,
    with_wsf: Option<f64>,
) -> AnnualClimateSummary {
    let (mean, range) = grid.mains_climate();
    let mut summary = AnnualClimateSummary::new(
        mean,
        range / 2.0,
        series.wind_speed_m_s.iter().sum::<f64>() / series.len().max(1) as f64,
    );
    if let Some(wsf) = with_wsf {
        summary = summary.with_ashrae_622_wsf(wsf);
    }
    summary
}

fn tick_from_row(
    timestamp_unix_s: i64,
    row: &hares_input::WeatherRow,
    effective_pressure_kpa: Option<f64>,
) -> WeatherTick {
    let mut tick = WeatherTick::new(
        timestamp_unix_s,
        row.dry_bulb_c,
        row.rel_humidity_pct / 100.0,
        row.ghi_w_m2,
        row.dni_w_m2,
        row.dhi_w_m2,
        row.wind_speed_m_s,
    )
    .with_dew_point_c(row.dew_point_c)
    .with_sky_temp_c(row.sky_temp_c)
    .with_opaque_sky_cover(row.opaque_sky_cover);
    if let Some(pressure_kpa) = effective_pressure_kpa {
        tick = tick.with_pressure_kpa(pressure_kpa);
    }
    tick
}

fn external_dwelling_config(
    hpxml: &std::path::Path,
    schedule: &std::path::Path,
    external: ExternalWeatherConfig,
    sim_config: SimulationConfig,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: Some(InputSource::Path(schedule.to_path_buf())),
        weather: WeatherInput::External(external),
        defaults: DefaultsSource::directory(project_root_path().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    }
}

fn resstock_external_config(
    with_wsf: bool,
) -> (
    ExternalWeatherConfig,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let dir = resstock_fixture();
    let hpxml = dir.join("home.xml");
    let schedule = dir.join("in.schedules.csv");
    let weather_path =
        project_root_path().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv");
    let site = fixture_site(&hpxml, &weather_path);
    let mut summary = AnnualClimateSummary::new(10.0, 12.0, 3.0);
    if with_wsf {
        summary = summary.with_ashrae_622_wsf(0.35);
    }
    (ExternalWeatherConfig::new(site, summary), hpxml, schedule)
}

/// A file-free external dwelling builds end to end (including the vented
/// crawlspace's Kiva foundation and required ASHRAE 62.2 WSF), seeds its
/// initial environment from `initial_weather`, and requires a fresh tick on
/// every step.
#[test]
fn external_weather_dwelling_builds_and_steps_without_a_file() {
    let (external, hpxml, schedule) = resstock_external_config(true);
    let start = DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("valid start");
    let initial_tick =
        WeatherTick::new(start.timestamp(), -5.0, 0.6, 0.0, 0.0, 0.0, 2.0).with_dew_point_c(-10.0);
    let external = external.with_initial_weather(initial_tick);
    let sim_config = simulation_config(
        start,
        Duration::hours(1),
        Duration::hours(2),
        Warmup::Disabled,
    );
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external dwelling builds");
    assert!(dwelling.is_external_weather());
    assert_eq!(dwelling.current_timestamp_unix_s(), start.timestamp());
    assert!(
        (dwelling.latest_env().weather.outdoor_temp_c - (-5.0)).abs() < 1e-12,
        "initial_weather seeds the assembly environment"
    );
    let initial_humidity_ratio = dwelling.latest_env().weather.outdoor_humidity_ratio;
    let initial_pressure_pa = dwelling.latest_env().weather.pressure_kpa * 1000.0;
    assert_eq!(
        initial_humidity_ratio.to_bits(),
        hares_physics::psychrometrics::humidity_ratio_from_tdp(-10.0, initial_pressure_pa)
            .to_bits(),
        "initial_weather supplied dew point drives the assembly humidity ratio"
    );
    assert!(
        dwelling
            .latest_env()
            .zones
            .iter()
            .all(|zone| zone.humidity_ratio.to_bits() == initial_humidity_ratio.to_bits()),
        "initial_weather also seeds every zone's humidity ratio"
    );

    // The initial tick is assembly-only: step 0 still requires a runtime tick.
    let rng_before = dwelling.rng.get_word_pos();
    let err = dwelling
        .step()
        .expect_err("external mode requires a tick on every step");
    assert!(err.to_string().contains("WeatherTick"), "{err}");
    assert_eq!(dwelling.clock.current_step(), 0);
    assert_eq!(dwelling.rng.get_word_pos(), rng_before);
    assert!(!dwelling.has_terminal_error());

    // The runtime tick replaces the initial weather on step 0.
    let tick = WeatherTick::new(start.timestamp(), 20.0, 0.5, 0.0, 0.0, 0.0, 2.0);
    let step_result = dwelling
        .step_with_weather(Some(tick))
        .expect("a valid tick steps");
    assert_eq!(step_result.timestamp, start.naive_local());
    assert_eq!(dwelling.clock.current_step(), 1);
    assert!(
        (dwelling.latest_env().weather.outdoor_temp_c - 20.0).abs() < 1e-12,
        "step 0 consumed the runtime tick, not the initial tick"
    );
}

/// External construction autosizes DX capacities through the ASHRAE 152
/// station fallback when no EPW design conditions exist.
#[test]
fn external_weather_autosizes_heating_without_file_design_conditions() {
    let fixture = cz4a_fixture();
    let hpxml = fixture.join("building.xml");
    let schedule = fixture.join("schedule.csv");
    let site = fixture_site(&hpxml, &canonical_weather());
    let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let external = ExternalWeatherConfig::new(site, AnnualClimateSummary::new(10.0, 12.0, 3.0));
    let mut config = external_dwelling_config(&hpxml, &schedule, external, sim_config);
    let xml = std::fs::read_to_string(&hpxml).expect("the HPXML reads");
    let without_capacities = xml.replacen(
        "              <HeatingCapacity dataSource='software'>71325.0</HeatingCapacity>\n",
        "",
        1,
    );
    assert_ne!(
        without_capacities, xml,
        "the DX heating capacity is removed"
    );
    config.hpxml = InputSource::Text(without_capacities.into());
    let mut file_config = config.clone();
    file_config.weather = WeatherInput::Path(canonical_weather());
    let file_dwelling = Dwelling::from_config(file_config)
        .expect("the identical HPXML autosizes with its EPW design conditions");
    let dwelling = Dwelling::from_config(config)
        .expect("external weather autosizes through ASHRAE 152 design conditions");
    for (source, dwelling) in [("file", &file_dwelling), ("external", &dwelling)] {
        let table = dwelling
            .hvac_stage_table("ASHP Heater")
            .expect("the autosized DX unit exposes its stage table");
        assert!(table.autosize, "{source} heater remains marked autosized");
        assert!(
            table.stage_capacities_w.is_some_and(|capacities| {
                !capacities.is_empty()
                    && capacities
                        .iter()
                        .all(|capacity| capacity.is_finite() && *capacity > 0.0)
            }),
            "{source} heater receives a positive finite capacity ladder"
        );
    }
}

/// A file-free conditioned basement initializes its Kiva domain from the
/// explicit annual climate harmonic rather than pretending a weather history
/// exists, then steps with a supplied tick.
#[test]
fn external_weather_conditioned_basement_uses_climate_harmonic_initialization() {
    let root = project_root_path();
    let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
    let schedule = root.join("data/examples/BEopt_example_schedule.csv");
    let site = fixture_site(
        &hpxml,
        &root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
    );
    let start = DateTime::parse_from_rfc3339("2019-01-15T00:00:00-07:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let climate = AnnualClimateSummary::new(9.0, 11.0, 3.0).with_ground_phase_day(40.0);
    let external = ExternalWeatherConfig::new(site, climate);
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external conditioned-basement dwelling builds");
    let domains = &dwelling.thermal_solver().config().ground_domains;
    assert_eq!(domains.len(), 1, "one connected basement foundation group");
    assert!(domains[0].domain.below_grade_depth_m > 0.0);
    match &domains[0].initialization {
        hares_envelope::GroundDomainInitialization::ApproximateHarmonic(weather) => {
            assert_eq!(weather.mean_ground_temp_c, 9.0);
            assert_eq!(weather.amplitude_c, 11.0);
            assert_eq!(weather.phase_day, 40.0);
            assert_eq!(weather.day_of_year, 15.0);
        }
        other => panic!("external Kiva initialization must be harmonic, got {other:?}"),
    }
    dwelling
        .step_with_weather(Some(WeatherTick::new(
            start.timestamp(),
            -5.0,
            0.6,
            0.0,
            0.0,
            0.0,
            2.0,
        )))
        .expect("the Kiva-coupled external dwelling steps");
    let state = dwelling
        .thermal_solver()
        .ground_domain(0)
        .expect("the basement domain is live")
        .export_state();
    assert!(state.cell_temperatures_c.iter().all(|t| t.is_finite()));
}

/// External weather's intentional climate harmonic initialization must not emit
/// the non-annual ground weather history fallback warning meant for truncated
/// weather files.
#[test]
fn external_weather_ground_harmonic_emits_no_non_annual_fallback_warning() {
    let root = project_root_path();
    let hpxml = root.join("tests/fixtures/hpxml/ochre_samples/base.xml");
    let schedule = root.join("data/examples/BEopt_example_schedule.csv");
    let site = fixture_site(
        &hpxml,
        &root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
    );
    let start = DateTime::parse_from_rfc3339("2019-01-15T00:00:00-07:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let climate = AnnualClimateSummary::new(9.0, 11.0, 3.0).with_ground_phase_day(40.0);
    let external = ExternalWeatherConfig::new(site, climate);
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external conditioned-basement dwelling builds");
    let warnings = dwelling.take_warnings();
    let false_fallbacks: Vec<_> = warnings
        .iter()
        .filter(|w| w.message.contains("non-annual ground weather history"))
        .collect();
    assert!(
        false_fallbacks.is_empty(),
        "external weather harmonic initialization must not emit a non-annual fallback warning; got {false_fallbacks:?}"
    );
}

/// Combining `WeatherInput::External` with a non-empty `SimulationConfig.site_location`
/// override fails closed across dwelling assembly and both site-offset resolvers
/// rather than silently ignoring the override.
#[test]
fn external_weather_rejects_conflicting_site_location_override() {
    let (external, hpxml, schedule) = resstock_external_config(true);
    let start = DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("valid start");
    let mut sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    sim_config.site_location = hares_input::SiteLocationOverride {
        utc_offset_h: Some(-5.0),
        ..hares_input::SiteLocationOverride::default()
    };

    let hpxml_input = InputSource::Path(hpxml.clone());
    let weather_input = WeatherInput::External(external.clone());

    let err = hares_core::dwelling::site_offset_from_inputs(
        &hpxml_input,
        &weather_input,
        &sim_config.site_location,
    )
    .expect_err("site_offset_from_inputs must reject external weather with site_location override");
    assert!(
        err.to_string().contains("site_location"),
        "offset error should name site_location: {err}"
    );

    let cache = hares_input::SiteMetaCache::new();
    let cached = hares_core::dwelling::site_offset_cached_with_diagnostics(
        &cache,
        &hpxml_input,
        &weather_input,
        &sim_config.site_location,
    );
    let err = cached.offset.expect_err(
        "site_offset_cached_with_diagnostics must reject external weather with site_location override",
    );
    assert!(
        err.to_string().contains("site_location"),
        "cached offset error should name site_location: {err}"
    );

    let err = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .err()
    .expect("Dwelling::from_config must reject external weather with site_location override");
    assert!(
        err.to_string().contains("site_location"),
        "assembly error should name site_location: {err}"
    );
}

/// Invalid or stale/future ticks fail closed before mutation, do not latch
/// `terminal_error`, and leave the next valid tick clean to apply.
#[test]
fn external_weather_tick_failures_are_atomic_and_retryable() {
    let (external, hpxml, schedule) = resstock_external_config(true);
    let start = DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external dwelling builds");

    let tick = WeatherTick::new(start.timestamp(), 5.0, 0.5, 0.0, 0.0, 0.0, 2.0);
    dwelling
        .step_with_weather(Some(tick))
        .expect("step 0 succeeds");
    let now_ts = dwelling.current_timestamp_unix_s();
    assert_eq!(now_ts, start.timestamp() + 900);
    let step_before = dwelling.clock.current_step();
    let rng_before = dwelling.rng.get_word_pos();
    let temp_before = dwelling.latest_env().weather.outdoor_temp_c.to_bits();
    let time_before = dwelling.latest_env().current_time;

    let stale = WeatherTick::new(now_ts - 1, 30.0, 0.5, 0.0, 0.0, 0.0, 2.0);
    let future = WeatherTick::new(now_ts + 3600, 30.0, 0.5, 0.0, 0.0, 0.0, 2.0);
    let invalid_dry_bulb = WeatherTick::new(now_ts, 55.1, 0.5, 0.0, 0.0, 0.0, 2.0);
    let invalid_rh = WeatherTick::new(now_ts, 10.0, 1.2, 0.0, 0.0, 0.0, 2.0);
    let invalid_solar = WeatherTick::new(now_ts, 10.0, 0.5, 1500.1, 0.0, 0.0, 2.0);
    let non_finite = WeatherTick::new(now_ts, f64::NAN, 0.5, 0.0, 0.0, 0.0, 2.0);
    let invalid_pressure =
        WeatherTick::new(now_ts, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0).with_pressure_kpa(10.0);
    let invalid_sky =
        WeatherTick::new(now_ts, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0).with_sky_temp_c(f64::NAN);
    let invalid_dew_point_nan =
        WeatherTick::new(now_ts, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0).with_dew_point_c(f64::NAN);
    let invalid_dew_point_range =
        WeatherTick::new(now_ts, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0).with_dew_point_c(-100.1);
    let invalid_dew_point_supersaturated =
        WeatherTick::new(now_ts, 10.0, 0.5, 0.0, 0.0, 0.0, 2.0).with_dew_point_c(25.0);

    for (name, bad) in [
        ("stale -1 s", stale),
        ("future +3600 s", future),
        ("dry bulb", invalid_dry_bulb),
        ("rh", invalid_rh),
        ("ghi", invalid_solar),
        ("nan", non_finite),
        ("pressure", invalid_pressure),
        ("sky", invalid_sky),
        ("dew point nan", invalid_dew_point_nan),
        ("dew point below range", invalid_dew_point_range),
        ("dew point supersaturated", invalid_dew_point_supersaturated),
    ] {
        let err = dwelling.step_with_weather(Some(bad)).expect_err(name);
        assert!(
            !err.to_string().is_empty(),
            "{name}: the error carries a cause"
        );
        assert_eq!(
            dwelling.clock.current_step(),
            step_before,
            "{name}: step unchanged"
        );
        assert_eq!(
            dwelling.rng.get_word_pos(),
            rng_before,
            "{name}: rng unchanged"
        );
        assert_eq!(
            dwelling.latest_env().weather.outdoor_temp_c.to_bits(),
            temp_before,
            "{name}: environment weather unchanged"
        );
        assert_eq!(
            dwelling.latest_env().current_time,
            time_before,
            "{name}: environment time unchanged"
        );
        assert!(!dwelling.has_terminal_error(), "{name}: no terminal latch");
    }

    let valid = WeatherTick::new(now_ts, 12.0, 0.5, 0.0, 0.0, 0.0, 2.0);
    dwelling
        .step_with_weather(Some(valid))
        .expect("a valid retry after failed ticks succeeds");
    assert_eq!(dwelling.clock.current_step(), step_before + 1);
}

/// A DST transition changes only the civil display offset; the exact UTC
/// timestamp check still accepts the step's standard-time epoch and rejects
/// stale or future epochs across the transition.
#[test]
fn external_weather_timestamp_check_is_exact_utc_across_dst() {
    let (external, hpxml, schedule) = resstock_external_config(true);
    let start = DateTime::parse_from_rfc3339("2018-03-11T01:00:00-08:00").expect("valid start");
    let mut sim_config = simulation_config(
        start,
        Duration::hours(1),
        Duration::hours(4),
        Warmup::Disabled,
    );
    sim_config.daylight_saving = hares_input::DaylightSavingMode::Hpxml;
    sim_config.civil_timezone = Some("America/Los_Angeles".to_string());
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external dwelling builds");
    for _ in 0..2 {
        let ts = dwelling.current_timestamp_unix_s();
        let tick = WeatherTick::new(ts, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0);
        dwelling
            .step_with_weather(Some(tick))
            .expect("the DST-transition step succeeds");
    }
    // Two steps after 01:00 standard time is 03:00 standard time (-08),
    // after the 02:00 spring-forward transition; the civil display offset is
    // now active while the UTC epoch check stays on the standard-time instant.
    let ts = dwelling.current_timestamp_unix_s();
    assert_eq!(
        ts,
        DateTime::parse_from_rfc3339("2018-03-11T03:00:00-08:00")
            .expect("time")
            .timestamp()
    );
    assert_eq!(dwelling.latest_env().dst_offset_secs, 3600);
    for offset in [-3600i64, -1, 1, 3600] {
        let bad = WeatherTick::new(ts + offset, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0);
        assert!(
            dwelling.step_with_weather(Some(bad)).is_err(),
            "offset {offset} s must reject"
        );
        assert_eq!(dwelling.clock.current_step(), 2);
    }
    let good = WeatherTick::new(ts, 5.0, 0.5, 0.0, 0.0, 0.0, 2.0);
    dwelling
        .step_with_weather(Some(good))
        .expect("the exact epoch succeeds");
    assert_eq!(dwelling.clock.current_step(), 3);
}

/// External weather fails closed on non-disabled warm-up, missing required
/// WSF, `simulate`, `Engine::run`, `Engine::run_dwelling`,
/// `run_warmup_converged`, and `resample_weather`.
#[test]
fn external_weather_fails_closed_for_file_entry_points() {
    let (external, hpxml, schedule) = resstock_external_config(true);
    let start = DateTime::parse_from_rfc3339("2018-01-01T00:00:00-08:00").expect("valid start");

    // Non-disabled warm-up is rejected before assembly.
    let warmup_config = simulation_config(
        start,
        Duration::hours(1),
        Duration::hours(2),
        Warmup::default(),
    );
    let err = Dwelling::from_config(external_dwelling_config(
        &hpxml,
        &schedule,
        external.clone(),
        warmup_config.clone(),
    ))
    .err()
    .expect("external weather rejects a non-disabled warm-up");
    assert!(err.to_string().contains("warmup"), "{err}");

    // A vented crawlspace needs the WSF; an absent value fails closed.
    let (no_wsf, hpxml2, schedule2) = resstock_external_config(false);
    let sim_config = simulation_config(
        start,
        Duration::hours(1),
        Duration::hours(2),
        Warmup::Disabled,
    );
    let err = Dwelling::from_config(external_dwelling_config(
        &hpxml2,
        &schedule2,
        no_wsf,
        sim_config.clone(),
    ))
    .err()
    .expect("missing ashrae_622_wsf must fail closed");
    assert!(err.to_string().contains("ashrae_622_wsf"), "{err}");

    // Build one valid external dwelling for the entry-point refusals.
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml,
        &schedule,
        external.clone(),
        sim_config.clone(),
    ))
    .expect("the external dwelling builds");
    let err = dwelling.simulate().expect_err("simulate refuses external");
    assert!(err.to_string().contains("external-weather"), "{err}");
    let engine = SimulationEngine::new();
    let err = engine
        .run_dwelling(&mut dwelling, &sim_config)
        .expect_err("run_dwelling refuses external");
    assert!(err.to_string().contains("external-weather"), "{err}");
    let err = engine
        .run(external_dwelling_config(
            &hpxml,
            &schedule,
            external.clone(),
            sim_config.clone(),
        ))
        .expect_err("engine run refuses external");
    assert!(err.to_string().contains("external-weather"), "{err}");
    let err = dwelling
        .run_warmup_converged(&hares_input::WarmupConfig::default())
        .expect_err("run_warmup_converged refuses external");
    assert!(err.to_string().contains("external-weather"), "{err}");
    assert_eq!(dwelling.clock.current_step(), 0);
    assert!(!dwelling.has_terminal_error());

    let site = fixture_site(
        &hpxml,
        &project_root_path().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv"),
    );
    let err = hares_core::resample_weather(&WeatherInput::External(external), &site, &sim_config)
        .expect_err("resample_weather refuses external");
    assert!(err.to_string().contains("External"), "{err}");
}

/// On a file-backed dwelling, one-shot `step_with_weather(Some(tick))`
/// built from the file row matches a normal file step bitwise, the next step
/// reverts to the file, and the run records the external-input replay blocker.
#[test]
fn file_backed_step_with_weather_overrides_exactly_one_step() {
    let fixture = cz4a_fixture();
    let weather_path = canonical_weather();
    let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::hours(1),
        Duration::hours(3),
        Warmup::Disabled,
    );
    let config = |weather: WeatherInput| DwellingConfig {
        hpxml: InputSource::Path(fixture.join("building.xml")),
        schedule: Some(InputSource::Path(fixture.join("schedule.csv"))),
        weather,
        defaults: DefaultsSource::directory(project_root_path().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config.clone(), None, 1, None),
        zone_manifest: None,
    };
    let mut file_dwelling = Dwelling::from_config(config(WeatherInput::Path(weather_path.clone())))
        .expect("the file-backed dwelling builds");
    let mut reference = Dwelling::from_config(config(WeatherInput::Path(weather_path.clone())))
        .expect("the reference dwelling builds");
    let parsed_handle =
        ParsedWeather::parse(&WeatherInput::Path(weather_path)).expect("the weather parses");
    let grid = parsed_handle
        .resampled_grid(
            3600,
            hares_input::FirstHour::Hour24,
            start.naive_local(),
            hares_input::WeatherYear::Typical,
        )
        .expect("the file weather resamples");

    file_dwelling.step().expect("step 0");
    reference.step().expect("reference step 0");

    let ts = file_dwelling.current_timestamp_unix_s();
    assert_eq!(ts, start.timestamp() + 3600);
    let row = grid.row_at(1);
    let override_tick = tick_from_row(ts, &row, Some(row.pressure_kpa));
    let override_result = file_dwelling
        .step_with_weather(Some(override_tick))
        .expect("override step succeeds");
    let reference_result = reference.step().expect("reference step 1");
    common::assert_step_bitwise(
        &override_result,
        &reference_result,
        "row-derived override step 1",
    );
    common::assert_zones_bitwise_equal(
        &file_dwelling.latest_env().zones,
        &reference.latest_env().zones,
        "row-derived override step 1 zones",
    );
    common::assert_weather_bitwise_equal(
        &reference.latest_env().weather,
        &file_dwelling.latest_env().weather,
        "row-derived override step 1 vs reference step 1",
    );

    // Next step reads the file again, matching the uninterrupted reference.
    let reverted_result = file_dwelling.step().expect("step 2");
    let reference_result = reference.step().expect("reference step 2");
    common::assert_step_bitwise(
        &reverted_result,
        &reference_result,
        "step 2 after the override",
    );
    common::assert_zones_bitwise_equal(
        &file_dwelling.latest_env().zones,
        &reference.latest_env().zones,
        "step 2 after the override zones",
    );
    common::assert_weather_bitwise_equal(
        &reference.latest_env().weather,
        &file_dwelling.latest_env().weather,
        "step 2 after the override reverts to file weather",
    );

    let result = file_dwelling.finish().expect("the run finishes");
    assert!(
        result
            .provenance
            .replay_blockers
            .contains(&hares_types::ReplayBlocker::ExternalInput),
        "a file-backed tick override records the external-input replay blocker"
    );
}

/// Compares two `StepResult`s' physically shared outputs: exact timestamp and
/// zone IDs, finite power channels and temperatures, and zone temperatures
/// within `max_temp_delta_c`. File-backed and external weather differ
/// deliberately in the non-tick ground/rain/wind-direction baseline, so their
/// zone temperatures agree to a bound rather than bitwise.
fn assert_step_physically_comparable(
    actual: &hares_core::StepResult,
    expected: &hares_core::StepResult,
    context: &str,
    conditioned_zone_ids: &[u16],
    max_conditioned_temp_delta_c: f64,
) {
    assert_eq!(actual.timestamp, expected.timestamp, "{context}: timestamp");
    for (name, value) in [
        ("net_electric_power_w", actual.net_electric_power_w),
        ("hvac_heating_w", actual.hvac_heating_w),
        ("hvac_cooling_w", actual.hvac_cooling_w),
        ("gas_power_w", actual.gas_power_w),
        (
            "expected net_electric_power_w",
            expected.net_electric_power_w,
        ),
        ("expected hvac_heating_w", expected.hvac_heating_w),
        ("expected hvac_cooling_w", expected.hvac_cooling_w),
        ("expected gas_power_w", expected.gas_power_w),
    ] {
        assert!(
            value.is_finite(),
            "{context}: {name} is not finite: {value}"
        );
    }
    assert_eq!(
        actual.zone_temperatures_c.len(),
        expected.zone_temperatures_c.len(),
        "{context}: zone count"
    );
    for ((actual_id, actual_temp), (expected_id, expected_temp)) in actual
        .zone_temperatures_c
        .iter()
        .zip(&expected.zone_temperatures_c)
    {
        assert_eq!(actual_id, expected_id, "{context}: zone id");
        assert!(
            actual_temp.is_finite() && expected_temp.is_finite(),
            "{context}: zone {actual_id:?} temperature is not finite"
        );
        if conditioned_zone_ids.contains(&actual_id.0) {
            assert!(
                (actual_temp - expected_temp).abs() <= max_conditioned_temp_delta_c,
                "{context}: conditioned zone {actual_id:?} temperatures differ by {} C \
                 (bound {max_conditioned_temp_delta_c} C): {actual_temp} vs {expected_temp}",
                (actual_temp - expected_temp).abs()
            );
        }
    }
}

/// Asserts conditioned-zone temperatures agree between two runs at the same
/// simulated end instant reached at different timesteps, whose per-step
/// `StepResult` timestamps differ by construction.
fn assert_conditioned_zone_temperatures_agree(
    actual: &hares_core::StepResult,
    expected: &hares_core::StepResult,
    context: &str,
    conditioned_zone_ids: &[u16],
    max_temp_delta_c: f64,
) {
    for ((actual_id, actual_temp), (expected_id, expected_temp)) in actual
        .zone_temperatures_c
        .iter()
        .zip(&expected.zone_temperatures_c)
    {
        assert_eq!(actual_id, expected_id, "{context}: zone id");
        if conditioned_zone_ids.contains(&actual_id.0) {
            assert!(
                (actual_temp - expected_temp).abs() <= max_temp_delta_c,
                "{context}: conditioned zone {actual_id:?} temperatures differ by {} C \
                 (bound {max_temp_delta_c} C): {actual_temp} vs {expected_temp}",
                (actual_temp - expected_temp).abs()
            );
        }
    }
}

/// External ticks built from a file's per-step weather rows match file-backed
/// stepping across dt in {900, 300, 60, 1} s on the tick-driven channels and
/// the Perez solar projection.
#[test]
fn external_ticks_match_file_backed_stepping_across_resolutions() {
    let fixture = cz4a_fixture();
    let hpxml = fixture.join("building.xml");
    let schedule = fixture.join("schedule.csv");
    let weather_path = canonical_weather();
    let site = fixture_site(&hpxml, &weather_path);
    let start = DateTime::parse_from_rfc3339("2023-01-01T08:00:00-07:00").expect("valid start");
    let parsed_handle = ParsedWeather::parse(&WeatherInput::Path(weather_path.clone()))
        .expect("the weather parses");
    let series = parsed_handle.series().expect("file weather");
    let addressing =
        hares_input::WeatherAddressing::new(&series, hares_input::WeatherYear::Typical)
            .expect("the file weather addresses");
    let raw_pressure_pa = series.pressure_kpa[0] * 1000.0;
    let rh_ratio = hares_physics::psychrometrics::humidity_ratio_from_rh(
        series.dry_bulb_c[0],
        series.rel_humidity_pct[0] / 100.0,
        raw_pressure_pa,
    );
    let dew_point_ratio = hares_physics::psychrometrics::humidity_ratio_from_tdp(
        series.dew_point_c[0],
        raw_pressure_pa,
    );
    assert_ne!(
        rh_ratio.to_bits(),
        dew_point_ratio.to_bits(),
        "the cz4a fixture separates RH-derived and dew-point-derived humidity ratios"
    );
    let mut first_resolution_end: Option<(u32, hares_core::StepResult)> = None;
    for step_secs in [900u32, 300, 60, 1] {
        let sim_config = simulation_config(
            start,
            Duration::seconds(i64::from(step_secs)),
            Duration::hours(1),
            Warmup::Disabled,
        );
        let grid = parsed_handle
            .resampled_grid(
                step_secs,
                hares_input::FirstHour::Hour24,
                start.naive_local(),
                hares_input::WeatherYear::Typical,
            )
            .expect("the grid resamples");
        let summary = climate_summary_from_grid(&grid, &series, None);
        let layout = hares_input::RecordLayout::new(series.meta.source_step_secs, step_secs)
            .expect("the run step layout");
        let start_record = addressing
            .record_at(start.naive_local())
            .expect("the start file record addresses");
        let start_secs_in_hour = (start.minute() * 60 + start.second()) as usize;
        let start_row_idx = layout.row_for_record(start_record, start_secs_in_hour, step_secs);
        let start_row = grid.row_at(start_row_idx);
        let effective_pressure =
            if series.meta.pressure_source == hares_input::PressureSource::Explicit {
                Some(start_row.pressure_kpa)
            } else {
                None
            };
        let initial_tick = tick_from_row(start.timestamp(), &start_row, effective_pressure);
        let external = ExternalWeatherConfig::new(site, summary).with_initial_weather(initial_tick);
        let mut file_dwelling = Dwelling::from_config(DwellingConfig {
            hpxml: InputSource::Path(hpxml.clone()),
            schedule: Some(InputSource::Path(schedule.clone())),
            weather: WeatherInput::Path(weather_path.clone()),
            defaults: DefaultsSource::directory(project_root_path().join("python/hares/defaults")),
            settings: DwellingSettings::new(sim_config.clone(), None, 1, None),
            zone_manifest: None,
        })
        .expect("the file-backed dwelling builds");
        let mut external_dwelling = Dwelling::from_config(external_dwelling_config(
            &hpxml, &schedule, external, sim_config,
        ))
        .expect("the external dwelling builds");
        let steps = 3600 / u64::from(step_secs);
        let conditioned_zone_ids: Vec<u16> = external_dwelling
            .resolved_model()
            .zones
            .iter()
            .filter(|zone| zone.is_conditioned)
            .map(|zone| zone.id.0)
            .collect();
        assert!(
            !conditioned_zone_ids.is_empty(),
            "the parity fixture has a conditioned zone"
        );
        let mut last_result: Option<hares_core::StepResult> = None;
        for step in 0..steps {
            let elapsed_secs = i64::try_from(step).expect("step fits") * i64::from(step_secs);
            let ts = start.timestamp() + elapsed_secs;
            let now = (start + Duration::seconds(elapsed_secs)).naive_local();
            let record = addressing
                .record_at(now)
                .expect("the current file record addresses");
            let secs_in_hour = (now.minute() * 60 + now.second()) as usize;
            let row_idx = layout.row_for_record(record, secs_in_hour, step_secs);
            let row = grid.row_at(row_idx);
            let effective_pressure =
                if series.meta.pressure_source == hares_input::PressureSource::Explicit {
                    Some(row.pressure_kpa)
                } else {
                    None
                };
            let tick = tick_from_row(ts, &row, effective_pressure);
            let file_result = file_dwelling.step().expect("file step");
            let external_result = external_dwelling
                .step_with_weather(Some(tick))
                .expect("external step");
            let context = format!("step {step} at {step_secs} s");
            common::assert_weather_tick_driven_bitwise_equal(
                &file_dwelling.latest_env().weather,
                &external_dwelling.latest_env().weather,
                &context,
            );
            assert_step_physically_comparable(
                &external_result,
                &file_result,
                &format!("{context} external vs file"),
                &conditioned_zone_ids,
                0.5,
            );
            if step == 0 {
                let weather = &external_dwelling.latest_env().weather;
                assert!(
                    weather.outdoor_temp_c < 0.0,
                    "the parity fixture starts sub-zero at {step_secs} s"
                );
                assert!(
                    weather
                        .solar_irradiance
                        .iter()
                        .any(|s| s.direct_w_m2 > 0.0 || s.diffuse_w_m2 > 0.0),
                    "the parity fixture projects nonzero daytime Perez irradiance at {step_secs} s"
                );
            }
            last_result = Some(external_result);
        }
        let last = last_result.expect("the resolution ran at least one step");
        if let Some((reference_secs, reference_result)) = &first_resolution_end {
            assert_conditioned_zone_temperatures_agree(
                &last,
                reference_result,
                &format!("hour-end at {step_secs} s vs {reference_secs} s"),
                &conditioned_zone_ids,
                0.5,
            );
        } else {
            first_resolution_end = Some((step_secs, last));
        }
    }
}

/// ResStock's elevation-derived pressure and synthesized dew points follow
/// the same exact row-to-tick path as explicit-pressure EPW weather.
#[test]
fn external_ticks_match_elevation_derived_file_pressure() {
    let dir = resstock_fixture();
    let hpxml = dir.join("home.xml");
    let schedule = dir.join("in.schedules.csv");
    let weather_path =
        project_root_path().join("tests/fixtures/resstock/2025.1/weather/G0600770_2018.csv");
    let site = fixture_site(&hpxml, &weather_path);
    let start = DateTime::parse_from_rfc3339("2018-01-01T08:00:00-08:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let parsed = ParsedWeather::parse(&WeatherInput::Path(weather_path.clone()))
        .expect("the ResStock weather parses");
    let series = parsed.series().expect("file weather");
    assert_eq!(
        series.meta.pressure_source,
        hares_input::PressureSource::ElevationDerived
    );
    let grid = parsed
        .resampled_grid(
            900,
            hares_input::FirstHour::Hour24,
            start.naive_local(),
            hares_input::WeatherYear::Typical,
        )
        .expect("the ResStock grid resamples");
    let summary = climate_summary_from_grid(&grid, &series, Some(0.35));
    let addressing =
        hares_input::WeatherAddressing::new(&series, hares_input::WeatherYear::Typical)
            .expect("the file weather addresses");
    let layout = hares_input::RecordLayout::new(series.meta.source_step_secs, 900)
        .expect("the run step layout");
    let start_record = addressing
        .record_at(start.naive_local())
        .expect("the start file record addresses");
    let start_secs_in_hour = (start.minute() * 60 + start.second()) as usize;
    let start_row_idx = layout.row_for_record(start_record, start_secs_in_hour, 900);
    let initial_tick = tick_from_row(start.timestamp(), &grid.row_at(start_row_idx), None);
    let external = ExternalWeatherConfig::new(site, summary).with_initial_weather(initial_tick);
    let mut file_dwelling = Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(hpxml.clone()),
        schedule: Some(InputSource::Path(schedule.clone())),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(project_root_path().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config.clone(), None, 1, None),
        zone_manifest: None,
    })
    .expect("the file-backed dwelling builds");
    let mut external_dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external dwelling builds");
    let conditioned_zone_ids: Vec<u16> = external_dwelling
        .resolved_model()
        .zones
        .iter()
        .filter(|zone| zone.is_conditioned)
        .map(|zone| zone.id.0)
        .collect();
    assert!(
        !conditioned_zone_ids.is_empty(),
        "the ResStock fixture has a conditioned zone"
    );
    for step in 0..4i64 {
        let elapsed_secs = step * 900;
        let now = start + Duration::seconds(elapsed_secs);
        let record = addressing
            .record_at(now.naive_local())
            .expect("the current file record addresses");
        let secs_in_hour = (now.minute() * 60 + now.second()) as usize;
        let row_idx = layout.row_for_record(record, secs_in_hour, 900);
        let tick = tick_from_row(now.timestamp(), &grid.row_at(row_idx), None);
        let file_result = file_dwelling.step().expect("file step");
        let external_result = external_dwelling
            .step_with_weather(Some(tick))
            .expect("external step");
        let context = format!("ResStock step {step}");
        common::assert_weather_tick_driven_bitwise_equal(
            &file_dwelling.latest_env().weather,
            &external_dwelling.latest_env().weather,
            &context,
        );
        assert_step_physically_comparable(
            &external_result,
            &file_result,
            &context,
            &conditioned_zone_ids,
            0.5,
        );
    }
}

/// A supplied dew point is the single authoritative moisture input for a
/// step: it drives humidity ratio, wet bulb, enthalpy, and omitted sky
/// temperature, with observed RH not reconciled against it.
#[test]
fn supplied_dew_point_drives_step_humidity_wet_bulb_enthalpy_and_sky() {
    let fixture = cz4a_fixture();
    let hpxml = fixture.join("building.xml");
    let schedule = fixture.join("schedule.csv");
    let weather_path = canonical_weather();
    let site = fixture_site(&hpxml, &weather_path);
    let start = DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let climate =
        AnnualClimateSummary::new(5.0, 12.0, 3.0).with_sky_model(SkyTempModel::ClarkAllen);
    let external = ExternalWeatherConfig::new(site, climate);
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external dwelling builds");
    let dry_bulb_c = 20.0;
    let rh = 0.9;
    let dew_point_c = 5.25;
    let pressure_kpa = 101.325;
    let opacity = 4.0;
    let tick = WeatherTick::new(start.timestamp(), dry_bulb_c, rh, 0.0, 0.0, 0.0, 2.0)
        .with_pressure_kpa(pressure_kpa)
        .with_dew_point_c(dew_point_c)
        .with_opaque_sky_cover(opacity);
    dwelling
        .step_with_weather(Some(tick))
        .expect("the supplied-dew-point step succeeds");
    let weather = &dwelling.latest_env().weather;
    let pressure_pa = pressure_kpa * 1000.0;
    let expected_ratio =
        hares_physics::psychrometrics::humidity_ratio_from_tdp(dew_point_c, pressure_pa);
    let rh_ratio =
        hares_physics::psychrometrics::humidity_ratio_from_rh(dry_bulb_c, rh, pressure_pa);
    assert_ne!(expected_ratio.to_bits(), rh_ratio.to_bits());
    assert_eq!(
        weather.outdoor_humidity_ratio.to_bits(),
        expected_ratio.to_bits()
    );
    assert_eq!(
        weather.outdoor_wet_bulb_c.to_bits(),
        hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
            dry_bulb_c,
            expected_ratio,
            pressure_pa,
        )
        .to_bits()
    );
    assert_eq!(
        weather.outdoor_enthalpy_j_kg.to_bits(),
        hares_physics::psychrometrics::moist_air_enthalpy(dry_bulb_c, expected_ratio).to_bits()
    );
    assert_eq!(
        weather.sky_temp_c.to_bits(),
        hares_input::compute_sky_temp_c(
            0.0,
            dry_bulb_c,
            dew_point_c,
            rh * 100.0,
            opacity,
            SkyTempModel::ClarkAllen,
        )
        .to_bits()
    );
}

/// A sub-zero external tick derives the ice-branch humidity ratio and dew
/// point exactly and projects daytime Perez irradiance onto the building's
/// surfaces.
#[test]
fn sub_zero_external_tick_psychrometrics_and_solar_projection() {
    let fixture = cz4a_fixture();
    let hpxml = fixture.join("building.xml");
    let schedule = fixture.join("schedule.csv");
    let weather_path = canonical_weather();
    let site = fixture_site(&hpxml, &weather_path);
    let start = DateTime::parse_from_rfc3339("2023-01-01T12:00:00-07:00").expect("valid start");
    let sim_config = simulation_config(
        start,
        Duration::minutes(15),
        Duration::hours(1),
        Warmup::Disabled,
    );
    let external = ExternalWeatherConfig::new(site, AnnualClimateSummary::new(-5.0, 15.0, 4.0));
    let mut dwelling = Dwelling::from_config(external_dwelling_config(
        &hpxml, &schedule, external, sim_config,
    ))
    .expect("the external dwelling builds");
    let tick = WeatherTick::new(start.timestamp(), -12.0, 0.8, 500.0, 350.0, 90.0, 3.0);
    dwelling
        .step_with_weather(Some(tick))
        .expect("the sub-zero step succeeds");
    let weather = &dwelling.latest_env().weather;
    let pressure_pa = weather.pressure_kpa * 1000.0;
    let expected_w = hares_physics::psychrometrics::humidity_ratio_from_rh(-12.0, 0.8, pressure_pa);
    let expected_dew_point = hares_physics::psychrometrics::dew_point(expected_w, pressure_pa);
    assert_eq!(
        weather.outdoor_humidity_ratio.to_bits(),
        expected_w.to_bits()
    );
    assert!(expected_dew_point < 0.0);
    assert!(weather.outdoor_wet_bulb_c.is_finite());
    assert!(weather.outdoor_enthalpy_j_kg.is_finite());
    assert!(weather.solar_altitude_deg > 0.0);
    assert!(!weather.solar_irradiance.is_empty());
    assert!(
        weather
            .solar_irradiance
            .iter()
            .any(|s| s.direct_w_m2 > 0.0 || s.diffuse_w_m2 > 0.0),
        "daytime Perez projection produces nonzero surface irradiance"
    );
}
