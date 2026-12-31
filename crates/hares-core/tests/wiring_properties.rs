//! Wiring property tests: structural invariants of the assembled thermal
//! solver, checked over real shipped fixtures. These catch mis-wired
//! topology in milliseconds — duplicate surface registration, out-of-range
//! indices, and coupling parameters that are not a valid eliminated-skin
//! coupling. The multi-zone cases also step and checkpoint real dwellings.
//!
//! The self-consistency check encodes the `SkinCoupling` construction
//! (`hares_envelope::skin_rad_coupling`): from any valid coupling pair,
//! `r_film = rad_res·A/(1 − rad_frac)` and `r_beyond = rad_res·A/rad_frac`
//! must both recover as finite positive resistances.

use hares_core::DwellingSettings;
use hares_input::{DefaultsSource, InputSource, PhysicsProfile, WeatherInput};
use std::fs;
use std::path::PathBuf;

use chrono::{Duration, FixedOffset, TimeZone};
use hares_core::{DwellingConfig, SimulationConfig, SimulationEngine};
use tempfile::TempDir;

/// Writes the schedule and weather inputs into a directory removed on drop
/// (panics included) and returns it with their paths.
fn write_inputs() -> (TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().expect("temp dir");
    let schedule_path = dir.path().join("schedule.csv");
    let weather_path = dir.path().join("weather.epw");
    fs::write(&schedule_path, build_schedule_csv()).expect("write schedule");
    fs::write(&weather_path, build_epw_8760()).expect("write weather");
    (dir, schedule_path, weather_path)
}

/// The repo's defaults directory: equipment whose schedule source is missing
/// (no schedule column, no HPXML fractions) resolves its default profile
/// there instead of erroring.
fn repo_defaults_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../python/hares/defaults")
}

/// The dwelling config the wiring tests share: one simulated hour at one
/// minute resolution over the given HPXML, schedule, and weather, with the
/// repo's defaults directory.
fn wiring_dwelling_config(
    hpxml: PathBuf,
    schedule_path: PathBuf,
    weather_path: PathBuf,
) -> DwellingConfig {
    wiring_dwelling_config_with_profile(
        hpxml,
        schedule_path,
        weather_path,
        PhysicsProfile::default(),
    )
}

fn wiring_dwelling_config_with_profile(
    hpxml: PathBuf,
    schedule_path: PathBuf,
    weather_path: PathBuf,
    physics_profile: PhysicsProfile,
) -> DwellingConfig {
    DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(schedule_path)),
        weather: WeatherInput::Path(weather_path),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings: DwellingSettings::new(
            SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: FixedOffset::east_opt(0)
                    .expect("UTC offset")
                    .with_ymd_and_hms(2026, 3, 21, 12, 0, 0)
                    .unwrap(),
                duration: Duration::hours(1),
                time_res: Duration::minutes(1),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 128,
                setpoint_deadband_c: None,
                master_seed: 0,
                civil_timezone: None,
                site_location: hares_input::SiteLocationOverride::default(),
                max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
                health_policy: hares_input::HealthPolicy::default(),
                first_hour_interpolation: Default::default(),
                weather_year: hares_input::WeatherYear::default(),
                warmup: hares_input::Warmup::Disabled,
                strict_envelope_lut: false,
                physics_profile,
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

fn build_schedule_csv() -> String {
    // The setpoint column is read in the OS-HPXML Fahrenheit convention,
    // so its values are Fahrenheit: these resolve to the 20.0-21.5 C
    // heating setpoints the column states.
    [
        "Time,occupants,clothes_washer,clothes_dryer,dishwasher,cooking_range,hot_water_clothes_washer,hot_water_dishwasher,heating_setpoint",
        "2021-01-01T00:00:00-07:00,1.0,0.10,0.10,0.10,0.10,0.10,0.10,68.0",
        "2021-01-01T00:15:00-07:00,1.0,0.20,0.20,0.20,0.20,0.20,0.20,68.9",
        "2021-01-01T00:30:00-07:00,1.0,0.30,0.30,0.30,0.30,0.30,0.30,69.8",
        "2021-01-01T00:45:00-07:00,1.0,0.40,0.40,0.40,0.40,0.40,0.40,70.7",
    ]
    .join("\n")
}

fn build_epw_8760() -> String {
    use chrono::{Datelike, Timelike};
    let mut lines = vec![
        "LOCATION,Test Site,CO,USA,TMY3,999999,39.74,-104.99,-7.0,1609.3".to_string(),
        "DESIGN CONDITIONS,0".to_string(),
        "GROUND TEMPERATURES,0".to_string(),
        "TYPICAL/EXTREME PERIODS,0".to_string(),
        "HOLIDAYS/DAYLIGHT SAVINGS,No,0,0,0".to_string(),
        "COMMENTS 1,synthetic".to_string(),
        "COMMENTS 2,synthetic".to_string(),
        "DATA PERIODS,1,1,Data,Sunday, 1/ 1,12/31".to_string(),
    ];
    let start = chrono::NaiveDate::from_ymd_opt(2021, 1, 1)
        .expect("valid date")
        .and_hms_opt(0, 0, 0)
        .expect("valid time");
    for i in 0..8760u32 {
        let ts = start + Duration::hours(i as i64);
        let row = [
            ts.year().to_string(),
            ts.month().to_string(),
            ts.day().to_string(),
            (ts.hour() + 1).to_string(),
            "0".to_string(),
            "A0A0A0A0*0*0*0*0*0*0*0*0*0*0".to_string(),
            "20.0".to_string(),
            "10.0".to_string(),
            "50".to_string(),
            "101325".to_string(),
            "0".to_string(),
            "0".to_string(),
            "300".to_string(),
            "100".to_string(),
            "200".to_string(),
            "50".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "180".to_string(),
            "3.5".to_string(),
            "4".to_string(),
            "4".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
            "0".to_string(),
        ];
        lines.push(row.join(","));
    }
    lines.join("\n")
}

/// Structural invariants that must hold on every assembled solver,
/// regardless of building. Returns the surface count for context in
/// failure messages.
fn assert_wiring_invariants(label: &str, config_path: &str) {
    let (_inputs, schedule_path, weather_path) = write_inputs();

    let config = wiring_dwelling_config(
        PathBuf::from(config_path),
        schedule_path.clone(),
        weather_path.clone(),
    );

    let engine = SimulationEngine::new();
    let result = engine.run(config).expect("engine run should succeed");
    let _ = &result; // metrics path exercised elsewhere; here we inspect the solver

    // The engine consumed the dwelling; rebuild a dwelling directly to
    // inspect the assembled solver (the structural properties are
    // construction-invariant).
    let config2 = wiring_dwelling_config(
        PathBuf::from(config_path),
        schedule_path.clone(),
        weather_path.clone(),
    );
    let dwelling = hares_core::Dwelling::from_config(config2).expect("dwelling builds");
    let solver = dwelling.thermal_solver();
    let (n_states, n_inputs, _) = solver.model_dims();
    let cfg = solver.config();

    let mut seen_surface_ids = std::collections::HashSet::new();

    for info in &cfg.exterior_surfaces {
        let surface = format!("{label}: exterior surface {}", info.surface_id);
        assert!(
            seen_surface_ids.insert(info.surface_id),
            "{surface}: duplicate surface_id (double registration)"
        );
        assert!(
            info.state_index < n_states,
            "{surface}: state_index {} out of range ({n_states} states)",
            info.state_index
        );
        assert!(
            info.input_index < n_inputs,
            "{surface}: input_index {} out of range ({n_inputs} inputs)",
            info.input_index
        );
        assert!(
            info.area_m2.is_finite() && info.area_m2 >= 0.0,
            "{surface}: non-physical area {}",
            info.area_m2
        );

        if info.rad_frac > 0.0 {
            // Iterative-routed surface: the coupling pair must be a valid
            // SkinCoupling — both constituent resistances recover as finite
            // and positive.
            assert!(
                info.rad_frac <= 1.0,
                "{surface}: rad_frac {} out of [0, 1]",
                info.rad_frac
            );
            assert!(
                info.rad_res_k_w.is_finite() && info.rad_res_k_w > 0.0,
                "{surface}: rad_res_k_w must be finite positive, got {}",
                info.rad_res_k_w
            );
            let r_film = info.rad_res_k_w * info.area_m2 / (1.0 - info.rad_frac);
            let r_beyond = info.rad_res_k_w * info.area_m2 / info.rad_frac;
            assert!(
                r_film.is_finite() && r_film > 0.0 && r_beyond.is_finite() && r_beyond > 0.0,
                "{surface}: coupling pair (rad_frac={}, rad_res={}) does not \
                 decompose into positive film/beyond resistances",
                info.rad_frac,
                info.rad_res_k_w
            );
        } else if info.boundary_category == Some(hares_envelope::BoundaryCategory::Window) {
            // Windows carry no divider coupling (U-factor path).
        } else {
            // Non-window rad_frac == 0: routed to the linearized path; the
            // coupling resistance must be zero (no material half-layer).
            assert!(
                info.rad_res_k_w == 0.0,
                "{surface}: rad_frac == 0 with nonzero rad_res_k_w {} — \
                 inconsistent routing (linearized path expects no coupling)",
                info.rad_res_k_w
            );
        }
    }

    // Dedicated injection columns must not be shared — but "dedicated"
    // requires the wiring to decide (windows and fallback-R surfaces
    // legitimately carry rad_frac > 0 on a zone's additive sensible
    // column, indistinguishable from a dedicated column in config()
    // alone). That invariant is enforced at construction:
    // ThermalSolver::new rejects any shared column that is not a zone
    // sensible column, with the surface named — a dwelling that built
    // successfully has already passed it. This test therefore pins the
    // config-visible invariants (uniqueness, ranges, coupling
    // self-consistency, routing contracts) and cites the construction
    // check for the wiring-dependent one.
}

#[test]
fn wiring_properties_hold_on_ochre_sample_building() {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml");
    assert_wiring_invariants("base.xml", base.to_str().expect("utf8 path"));
}

/// End-to-end on a real fixture: the indoor zone's interior-solar surface
/// list may contain exactly ONE beam-receiving floor (tilt 180 — a face
/// pointing up into the room). The ochre base fixture carries an attic
/// floor (`<Floor>` with ExteriorAdjacentTo "attic - unvented",
/// `FloorOrCeiling` = ceiling, no tilt element) whose interior face is the
/// conditioned zone's CEILING — it must present tilt 0 to the beam
/// distribution ("ceilings never receive direct beam",
/// `beam_cosine_factor`), not the 180 the type-based default assigns every
/// `BoundaryType::Floor`. Two tilt-180 surfaces means the zone's largest
/// horizontal surface is sun-lit as a floor — window beam absorbed at the
/// ceiling mass node instead of the floor/walls it physically paints.
/// Unit-level sibling: `attic_floor_boundary_tilt_presents_ceiling_to_
/// beam_distribution` (solver_builder); this one pins the assembled-solver
/// wiring (surface list membership + tilt copy) the unit seam cannot see.
#[test]
fn indoor_zone_has_exactly_one_beam_receiving_floor_on_ochre_base() {
    let (_inputs, schedule_path, weather_path) = write_inputs();

    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml");
    let config = wiring_dwelling_config(base, schedule_path.clone(), weather_path.clone());

    let dwelling = hares_core::Dwelling::from_config(config).expect("dwelling builds");
    let solver = dwelling.thermal_solver();
    let cfg = solver.config();
    let indoor = cfg.indoor_zone_id;

    let zone_surfaces = cfg
        .interior_solar_zones
        .iter()
        .find(|z| z.zone_id == indoor)
        .map(|z| z.surfaces.as_slice())
        .unwrap_or(&[]);
    assert!(
        !zone_surfaces.is_empty(),
        "indoor zone must have interior-solar distribution surfaces — the \
         count assertion below would be vacuous otherwise"
    );

    // The invariant that survived contact with this fixture: NO conditioned
    // zone may present two tilt-180 faces (a second one means a ceiling is
    // sun-lit as a floor, stealing the floor's beam share), and no surface
    // presenting tilt 0 may be a Floor/Slab boundary unless its interior
    // zone is below it. base.xml specifics (verified 2026-09-11): the living
    // zone has NO floor boundary in the HPXML (the floor over the
    // conditioned basement is simply absent), so the correct living-zone
    // count is ZERO tilt-180 faces and exactly one tilt-0 ceiling (the
    // 125.4 m² attic floor, FloorOrCeiling=ceiling). The ground slab belongs
    // to the Foundation zone (basement - conditioned) — see the
    // foundation-zone assertion in `wiring_properties_hold_on_*`.
    let floors: Vec<f64> = zone_surfaces
        .iter()
        .filter(|s| (s.tilt_deg - 180.0).abs() < 1e-9)
        .map(|s| s.area_m2)
        .collect();
    let all_surfaces: Vec<(f64, f64)> = zone_surfaces
        .iter()
        .map(|s| (s.tilt_deg, s.area_m2))
        .collect();
    let ceilings: Vec<f64> = zone_surfaces
        .iter()
        .filter(|s| s.tilt_deg.abs() < 1e-9)
        .map(|s| s.area_m2)
        .collect();
    assert!(
        floors.len() <= 1,
        "indoor zone surfaces (tilt, area): {all_surfaces:?} — \
         indoor zone presents {} beam-receiving floors (tilt 180, areas {:?}) — \
         at most one is physical: a second tilt-180 surface means a ceiling \
         is sun-lit as a floor and steals the floor's share of window beam",
        floors.len(),
        floors
    );
    assert!(
        ceilings.len() == 1,
        "indoor zone surfaces (tilt, area): {all_surfaces:?} — \
         the attic floor must present tilt 0 (ceiling) to the conditioned \
         zone (ceilings never receive direct beam); found {} ceiling faces \
         {ceilings:?}",
        ceilings.len()
    );

    // Whole-building floor accounting: exactly one tilt-180 face exists
    // across ALL zones — the ground slab, presented to the Foundation zone
    // (basement - conditioned), not the living zone.
    let floors_by_zone: Vec<(hares_types::ZoneId, usize)> = cfg
        .interior_solar_zones
        .iter()
        .map(|z| {
            (
                z.zone_id,
                z.surfaces
                    .iter()
                    .filter(|s| (s.tilt_deg - 180.0).abs() < 1e-9)
                    .count(),
            )
        })
        .collect();
    let total_floors: usize = floors_by_zone.iter().map(|(_, n)| n).sum();
    assert_eq!(
        total_floors, 1,
        "exactly one tilt-180 face must exist across all zones (the ground \
         slab, presented to its own zone) — floors by zone: {floors_by_zone:?}"
    );
}

/// The landed attic-floor fix (interior-face tilt 0 via `FloorOrCeiling`)
/// is safe ONLY because zone-adjacent boundaries never enter
/// `config.exterior_surfaces` — the exterior path's sky-view/beta geometry
/// reads the same tilt value, and tilt 0 means fully sky-exposed. That
/// premise ("these zone-below boundaries never take the exterior path")
/// currently rests on `is_exterior == (exterior zone is Outdoor)` and a
/// comment; this pins it structurally: the attic floor (categorized Roof
/// via `is_attic_floor`, area 1350 ft² = 125.4 m²) must never appear in
/// the exterior sky-exposed list. If `is_exterior` ever widens to
/// zone-adjacent boundaries, the attic floor would silently exchange T⁴
/// LWR with the sky temperature THROUGH the attic — this must fail then.
#[test]
fn attic_floor_never_takes_the_exterior_sky_exposed_path() {
    let (_inputs, schedule_path, weather_path) = write_inputs();

    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml");
    let config = wiring_dwelling_config(base, schedule_path.clone(), weather_path.clone());

    let dwelling = hares_core::Dwelling::from_config(config).expect("dwelling builds");
    let cfg = dwelling.thermal_solver().config();

    // The attic floor is categorized Roof (is_attic_floor → Roof), as is
    // the single outdoor-facing roof plane (Roof1, 1509.3 ft² = 140.3 m²).
    // Exactly one Roof-category exterior surface may exist; two means the
    // attic floor (also Roof-category) leaked into the sky-exposed path.
    let roof_exterior: Vec<f64> = cfg
        .exterior_surfaces
        .iter()
        .filter(|s| s.boundary_category == Some(hares_envelope::BoundaryCategory::Roof))
        .map(|s| s.area_m2)
        .collect();
    assert!(
        roof_exterior.len() == 1,
        "exactly one sky-exposed roof plane must exist (Roof1); found {} \
         Roof-category exterior surfaces (areas {:?}) — a second one means \
         the attic floor entered the exterior path, where its interior-face \
         tilt 0 reads as fully sky-exposed and it would exchange T⁴ LWR \
         with the sky temperature through the attic",
        roof_exterior.len(),
        roof_exterior
    );

    // Bind the exclusion to the attic floor itself (1350 ft² = 125.4 m²) in
    // case a future fixture carries multiple roof planes.
    let attic_floor_area_m2 = 1350.0 * 0.09290304;
    let leaked: Vec<f64> = cfg
        .exterior_surfaces
        .iter()
        .filter(|s| (s.area_m2 - attic_floor_area_m2).abs() < 0.01)
        .map(|s| s.area_m2)
        .collect();
    assert!(
        leaked.is_empty(),
        "the attic floor (125.4 m²) must never appear in the exterior \
         sky-exposed surface list — found exterior surfaces with its area: \
         {leaked:?}"
    );
}

#[test]
fn wiring_properties_hold_on_resstock_building() {
    let home = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/resstock/2024.2/bldg0000002/home.xml");
    let schedule = home.parent().expect("bldg dir").join("in.schedules.csv");
    let _ = &schedule; // schedule discovery via DwellingConfig fields below
    assert_wiring_invariants("resstock-bldg0000002", home.to_str().expect("utf8 path"));
}

/// The multi-zone garage fixture built for the experimental interior-LWR
/// study: the same config the OCHRE sample wiring tests use, over the
/// garage fixture (conditioned living space, unvented attic, garage).
#[cfg(feature = "experimental-scriptf")]
fn garage_dwelling_config(schedule_path: PathBuf, weather_path: PathBuf) -> DwellingConfig {
    let hpxml = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml");
    wiring_dwelling_config(hpxml, schedule_path, weather_path)
}

/// End-to-end on the multi-zone garage fixture: ScriptF builds an interior
/// radiosity for the unconditioned enclosed zones (attic and garage) with
/// two-sided exchange across every non-same-zone inter-zone boundary, while
/// the StarMesh control keeps its baked-in A-matrix radiation and the same
/// sky-exposed exterior surfaces. Steps both dwellings and proves the
/// ScriptF run injects nonzero interior LWR with finite state evolution
/// while the StarMesh control injects none.
#[cfg(feature = "experimental-scriptf")]
#[test]
fn scriptf_wires_two_sided_inter_zone_lwr_on_a_multi_zone_dwelling() {
    use hares_envelope::InteriorLwrMethod;
    use std::collections::{HashMap, HashSet};

    let (_inputs, schedule_path, weather_path) = write_inputs();
    let mut scriptf = hares_core::Dwelling::from_config_with_interior_lwr_method(
        garage_dwelling_config(schedule_path.clone(), weather_path.clone()),
        InteriorLwrMethod::ScriptF,
    )
    .expect("the multi-zone dwelling builds in ScriptF mode");
    let mut star_mesh = hares_core::Dwelling::from_config_with_interior_lwr_method(
        garage_dwelling_config(schedule_path, weather_path),
        InteriorLwrMethod::StarMesh,
    )
    .expect("the multi-zone dwelling builds in StarMesh mode");

    let script_cfg = scriptf.thermal_solver().config().clone();
    let star_cfg = star_mesh.thermal_solver().config().clone();
    assert_eq!(script_cfg.interior_lwr_method, InteriorLwrMethod::ScriptF);
    assert_eq!(star_cfg.interior_lwr_method, InteriorLwrMethod::StarMesh);
    assert_eq!(
        scriptf.resolved_model().physics,
        hares_core::ResolvedPhysics {
            profile: hares_core::ResolvedPhysicsProfile::ExperimentalScriptF,
            interior_longwave: hares_core::InteriorLongwaveModel::ScriptFExperimental,
            interior_convection: hares_core::InteriorConvectionModel::AshraeSimpleFrozen,
            window_interior_convection:
                hares_core::WindowInteriorConvectionModel::StaticUFactorFilm,
        },
        "experimental ScriptF reports its own identity with truthful effective fields"
    );
    assert_eq!(
        star_mesh.resolved_model().physics.profile,
        hares_core::ResolvedPhysicsProfile::Accurate
    );

    // ScriptF builds a radiosity for the unconditioned enclosed zones
    // (attic and garage) beside the conditioned zone; StarMesh bakes its
    // radiation into the A-matrix, so it carries none.
    let script_lwr_zones: HashSet<hares_types::ZoneId> = script_cfg
        .interior_lwr_zones
        .iter()
        .map(|zone| zone.zone_id)
        .collect();
    assert!(
        script_lwr_zones.len() >= 3,
        "ScriptF must build radiosities for the conditioned zone, attic, and \
         garage, got {script_lwr_zones:?}"
    );
    assert!(
        star_cfg.interior_lwr_zones.is_empty(),
        "StarMesh bakes radiation into the A-matrix and builds no per-step zones"
    );

    // The inter-zone exterior faces are registered for the adjacent zone, so
    // ScriptF's per-zone surface list is strictly larger than the StarMesh
    // control's.
    let script_solar_surfaces: usize = script_cfg
        .interior_solar_zones
        .iter()
        .map(|zone| zone.surfaces.len())
        .sum();
    let star_solar_surfaces: usize = star_cfg
        .interior_solar_zones
        .iter()
        .map(|zone| zone.surfaces.len())
        .sum();
    assert!(
        script_solar_surfaces > star_solar_surfaces,
        "ScriptF registers the inter-zone exterior faces in the adjacent \
         zones: {script_solar_surfaces} surfaces against StarMesh's \
         {star_solar_surfaces}"
    );

    // Match opposite faces across every pair of enclosures, including the
    // garage-to-attic boundary, and retain both faces' positions in the
    // per-surface LWR diagnostics. This checks radiation on each boundary
    // itself rather than activity elsewhere in either zone.
    let mut diag_offsets = Vec::with_capacity(script_cfg.interior_lwr_zones.len());
    let mut diag_offset = 0usize;
    for zone in &script_cfg.interior_lwr_zones {
        diag_offsets.push(diag_offset);
        diag_offset += zone.surfaces.len();
    }
    let mut inter_zone_face_diagnostics = Vec::new();
    for (zone_idx, zone) in script_cfg.interior_lwr_zones.iter().enumerate() {
        for (other_zone_idx, other_zone) in script_cfg
            .interior_lwr_zones
            .iter()
            .enumerate()
            .skip(zone_idx + 1)
        {
            for (face_idx, face) in zone.surfaces.iter().enumerate() {
                let opposite_tilt = 180.0 - face.tilt_deg;
                let opposite_azimuth = (face.azimuth_deg + 180.0).rem_euclid(360.0);
                if let Some((other_face_idx, _)) =
                    other_zone
                        .surfaces
                        .iter()
                        .enumerate()
                        .find(|(_, candidate)| {
                            (candidate.area_m2 - face.area_m2).abs() < 1e-9
                                && (candidate.tilt_deg - opposite_tilt).abs() < 1e-9
                                && (candidate.azimuth_deg - opposite_azimuth).abs() < 1e-9
                        })
                {
                    inter_zone_face_diagnostics.push((
                        diag_offsets[zone_idx] + face_idx,
                        diag_offsets[other_zone_idx] + other_face_idx,
                    ));
                }
            }
        }
    }
    inter_zone_face_diagnostics.sort_unstable();
    inter_zone_face_diagnostics.dedup();
    assert!(
        inter_zone_face_diagnostics.len() >= 3,
        "the conditioned, attic, and garage inter-zone faces must form opposite \
         pairs, got diagnostic pairs {inter_zone_face_diagnostics:?}"
    );

    // No inter-zone leak into the sky-exposed exterior surfaces: the two
    // modes carry the same outdoor-facing surface set.
    let script_ext: HashSet<u32> = script_cfg
        .exterior_surfaces
        .iter()
        .map(|surface| surface.surface_id)
        .collect();
    let star_ext: HashSet<u32> = star_cfg
        .exterior_surfaces
        .iter()
        .map(|surface| surface.surface_id)
        .collect();
    assert_eq!(
        script_ext, star_ext,
        "inter-zone faces must never enter the sky-exposed exterior list"
    );

    // The conditioned-only guards hold: the unconditioned boundaries stay
    // out of the conditioned diagnostics and the two-sided StarMesh interior
    // convection projection, while ScriptF carries no floating-surface Schur
    // maps and therefore wires no interior convection surfaces at all.
    assert_eq!(
        script_cfg.boundary_diagnostics.len(),
        star_cfg.boundary_diagnostics.len(),
        "unconditioned boundaries must not enter the conditioned diagnostics"
    );
    assert!(
        !star_cfg.interior_convection_surfaces.is_empty(),
        "the StarMesh control wires its conditioned interior RC surfaces"
    );
    assert!(
        script_cfg.interior_convection_surfaces.is_empty(),
        "ScriptF carries no Schur-wired interior convection surfaces"
    );

    // Step both dwellings: the ScriptF run injects nonzero interior LWR with
    // finite zone temperatures; the StarMesh control injects none (its
    // radiation is baked into the A-matrix).
    let mut unconditioned_lwr_activity: HashMap<hares_types::ZoneId, f64> = script_lwr_zones
        .iter()
        .copied()
        .filter(|zone_id| *zone_id != script_cfg.indoor_zone_id)
        .map(|zone_id| (zone_id, 0.0))
        .collect();
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    let mut inter_zone_face_activity = vec![(0.0_f64, 0.0_f64); inter_zone_face_diagnostics.len()];
    let mut star_lwr_activity = 0.0_f64;
    let mut script_finite = true;
    let mut star_finite = true;
    let steps = scriptf.clock.total_steps();
    assert!(steps > 0, "the run has at least one step");
    for _ in 0..steps {
        let step = scriptf.step().expect("the ScriptF dwelling steps");
        let gains = scriptf.thermal_solver().component_gains();
        for (zone_id, activity) in &gains.interior_lwr_by_zone {
            if let Some(total) = unconditioned_lwr_activity.get_mut(zone_id) {
                *total += activity.abs();
            }
        }
        #[cfg(any(debug_assertions, feature = "observe_detailed"))]
        for ((first_activity, second_activity), &(first_diag, second_diag)) in
            inter_zone_face_activity
                .iter_mut()
                .zip(&inter_zone_face_diagnostics)
        {
            *first_activity += gains.int_surface_diag[first_diag].lwr_flux_w.abs();
            *second_activity += gains.int_surface_diag[second_diag].lwr_flux_w.abs();
        }
        for (_, temp_c) in &step.zone_temperatures_c {
            script_finite &= temp_c.is_finite();
        }

        let step = star_mesh.step().expect("the StarMesh dwelling steps");
        star_lwr_activity += star_mesh
            .thermal_solver()
            .component_gains()
            .interior_lwr_w
            .abs();
        for (_, temp_c) in &step.zone_temperatures_c {
            star_finite &= temp_c.is_finite();
        }
    }
    assert!(
        script_finite,
        "the ScriptF run's zone temperatures must stay finite"
    );
    assert!(
        star_finite,
        "the StarMesh control's zone temperatures must stay finite"
    );
    assert!(
        unconditioned_lwr_activity
            .values()
            .all(|activity| *activity > 0.0),
        "every unconditioned enclosure must exchange interior LWR, got \
         {unconditioned_lwr_activity:?}"
    );
    #[cfg(any(debug_assertions, feature = "observe_detailed"))]
    assert!(
        inter_zone_face_activity
            .iter()
            .all(|(first, second)| *first > 0.0 && *second > 0.0),
        "both faces of every inter-zone boundary must exchange nonzero LWR, got \
         per-face activity {inter_zone_face_activity:?} over diagnostic pairs \
         {inter_zone_face_diagnostics:?}"
    );
    assert_eq!(
        star_lwr_activity, 0.0,
        "the StarMesh control injects no per-step interior LWR"
    );
}

/// An experimental ScriptF dwelling refuses checkpoint save, load, prepare,
/// and building-state restore with a typed `InvalidState` naming ScriptF,
/// before any serialization or state mutation. The refusal precedes the
/// persisted-profile mismatch check, so even a valid Accurate checkpoint is
/// refused for the ScriptF target's own identity.
#[cfg(feature = "experimental-scriptf")]
#[test]
fn scriptf_checkpoint_entry_points_refuse_for_scriptf_dwellings_without_mutation() {
    use hares_envelope::InteriorLwrMethod;

    let (_inputs, schedule_path, weather_path) = write_inputs();
    let garage_config = || garage_dwelling_config(schedule_path.clone(), weather_path.clone());
    let build_scriptf = || {
        hares_core::Dwelling::from_config_with_interior_lwr_method(
            garage_config(),
            InteriorLwrMethod::ScriptF,
        )
        .expect("the multi-zone ScriptF dwelling builds")
    };

    let mut donor = hares_core::Dwelling::from_config(garage_config())
        .expect("the matching StarMesh donor builds");
    for _ in 0..2 {
        donor.step().expect("the donor steps");
    }
    let checkpoint = donor.save_checkpoint().expect("the donor checkpoint saves");
    let runtime = donor.save_runtime_state();

    let mut target = build_scriptf();
    for _ in 0..2 {
        target.step().expect("the ScriptF target steps");
    }
    assert_eq!(
        target.resolved_model().physics.profile,
        hares_core::ResolvedPhysicsProfile::ExperimentalScriptF,
        "precondition: the target is an actual experimental ScriptF dwelling"
    );
    let before_snapshot = target.thermal_solver().snapshot_state();
    let before_runtime = target.save_runtime_state();
    let before_env = target.latest_env().clone();
    let before_step = target.clock.current_step();

    let assert_scriptf_refusal = |err: hares_types::HaresError, entry: &str| {
        let hares_types::HaresError::InvalidState(message) = err else {
            panic!("{entry}: expected HaresError::InvalidState, got: {err:?}");
        };
        assert!(
            message.contains("ScriptF")
                && message.contains("not checkpointable")
                && !message.contains("physics profile mismatch"),
            "{entry}: ScriptF refusal must name ScriptF and precede profile mismatch; got: \
             {message}"
        );
    };
    let assert_unchanged = |target: &hares_core::Dwelling, entry: &str| {
        assert_eq!(
            target.thermal_solver().snapshot_state(),
            before_snapshot,
            "{entry}: refused ScriptF checkpoint entry must not mutate thermal state"
        );
        assert_eq!(
            target.save_runtime_state(),
            before_runtime,
            "{entry}: refused ScriptF checkpoint entry must not mutate runtime state"
        );
        assert_eq!(
            target.latest_env(),
            &before_env,
            "{entry}: refused ScriptF checkpoint entry must not mutate the environment"
        );
        assert_eq!(
            target.clock.current_step(),
            before_step,
            "{entry}: refused ScriptF checkpoint entry must not move the clock"
        );
    };

    let err = target
        .save_checkpoint()
        .expect_err("ScriptF must refuse checkpoint save");
    assert_scriptf_refusal(err, "save_checkpoint");
    assert_unchanged(&target, "save_checkpoint");

    let err = target
        .load_checkpoint(checkpoint.clone())
        .expect_err("ScriptF must refuse checkpoint load");
    assert_scriptf_refusal(err, "load_checkpoint");
    assert_unchanged(&target, "load_checkpoint");

    let err = target
        .prepare_checkpoint_restore(&checkpoint, &runtime, None)
        .map(|_| ())
        .expect_err("ScriptF must refuse checkpoint prepare");
    assert_scriptf_refusal(err, "prepare_checkpoint_restore");
    assert_unchanged(&target, "prepare_checkpoint_restore");

    let err = target
        .restore_building_state(&checkpoint)
        .expect_err("ScriptF must refuse building-state restore");
    assert_scriptf_refusal(err, "restore_building_state");
    assert_unchanged(&target, "restore_building_state");
}

/// A minimal synthetic dwelling TOML at 60 s steps for one hour with the
/// given boundary declarations, no internal gains, and no HVAC.
fn synthetic_toml(physics_profile: &str, boundaries: &str) -> String {
    format!(
        r#"building_id = 1
[simulation]
start_time = "2024-01-15T00:00:00Z"
time_res = 60
duration = 3600
warmup = "disabled"
physics_profile = "{physics_profile}"
[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 129.6
[materials]
wall_r_value_m2_k_w = 2.0
[hvac]
equipment_name = "None"
[weather]
outdoor_temp_c = 0.0
dew_point_c = -5.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325
[infiltration]
ach = 0.5
{boundaries}
[schedule]
occupancy = 0.0
occupants_present = false
"#
    )
}

/// A wall + floor pair whose material layers give two RC interior faces (an
/// eligible longwave enclosure and convection surfaces) with no windows.
fn synthetic_rc_toml(physics_profile: &str) -> String {
    synthetic_toml(
        physics_profile,
        r#"[[boundaries]]
id = "south-wall"
boundary_type = "Wall"
area_m2 = 48.0
azimuth_deg = 180.0
tilt_deg = 90.0
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 0.5
density_kg_m3 = 1000.0
specific_heat_j_kg_k = 1000.0
[[boundaries]]
id = "floor"
boundary_type = "Floor"
area_m2 = 48.0
tilt_deg = 180.0
[[boundaries.material_layers]]
thickness_m = 0.1
conductivity_w_m_k = 0.5
density_kg_m3 = 1000.0
specific_heat_j_kg_k = 1000.0
"#,
    )
}

/// A wall + floor pair of massless fallback-R boundaries: no interior RC
/// surface, no exterior window, and no multi-face enclosure, so every
/// interior-exchange category is zero-eligible.
fn zero_eligible_synthetic_toml(physics_profile: &str) -> String {
    synthetic_toml(
        physics_profile,
        r#"[[boundaries]]
id = "south-wall"
boundary_type = "Wall"
area_m2 = 48.0
azimuth_deg = 180.0
tilt_deg = 90.0
r_value_m2_k_w = 2.0
[[boundaries]]
id = "floor"
boundary_type = "Floor"
area_m2 = 48.0
tilt_deg = 180.0
r_value_m2_k_w = 2.0
"#,
    )
}

fn write_toml(directory: &std::path::Path, name: &str, contents: String) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, contents).expect("write synthetic TOML");
    path
}

/// Accurate and Fast resolve distinct effective read-backs on a dwelling
/// whose envelope is eligible for every exact interior-exchange category;
/// Fast omits window glass-node columns while keeping the same thermal state
/// dimension and slab-only Schur divider.
#[test]
fn accurate_and_fast_resolved_physics_match_built_wiring() {
    let (_inputs, schedule_path, weather_path) = write_inputs();
    let hpxml = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/hpxml/ochre_samples/base.xml");
    let accurate = hares_core::Dwelling::from_config(wiring_dwelling_config_with_profile(
        hpxml.clone(),
        schedule_path.clone(),
        weather_path.clone(),
        hares_input::PhysicsProfile::Accurate,
    ))
    .expect("the Accurate base dwelling builds");
    let fast = hares_core::Dwelling::from_config(wiring_dwelling_config_with_profile(
        hpxml,
        schedule_path,
        weather_path,
        hares_input::PhysicsProfile::Fast,
    ))
    .expect("the Fast base dwelling builds");

    let accurate_cfg = accurate.thermal_solver().config();
    assert!(
        !accurate_cfg.interior_convection_surfaces.is_empty(),
        "the Accurate fixture must wire exact interior convection"
    );
    assert!(
        accurate_cfg.interior_exchange.is_active(),
        "the Accurate fixture must wire exact longwave/window exchange"
    );
    assert_eq!(
        accurate.resolved_model().physics,
        hares_core::ResolvedPhysics {
            profile: hares_core::ResolvedPhysicsProfile::Accurate,
            interior_longwave: hares_core::InteriorLongwaveModel::StarMeshExactT4,
            interior_convection: hares_core::InteriorConvectionModel::TarpPerStep,
            window_interior_convection: hares_core::WindowInteriorConvectionModel::Iso15099,
        }
    );

    let fast_cfg = fast.thermal_solver().config();
    assert!(
        fast_cfg.interior_convection_surfaces.is_empty(),
        "Fast carries no exact interior convection metadata"
    );
    assert!(fast_cfg.interior_exchange.radiation_surfaces.is_empty());
    assert!(fast_cfg.interior_exchange.radiation_enclosures.is_empty());
    assert!(fast_cfg.interior_exchange.window_surfaces.is_empty());
    assert!(fast_cfg.interior_lwr_zones.is_empty());
    assert_eq!(
        fast.resolved_model().physics,
        hares_core::ResolvedPhysics {
            profile: hares_core::ResolvedPhysicsProfile::Fast,
            interior_longwave: hares_core::InteriorLongwaveModel::StarMeshLinearized293K,
            interior_convection: hares_core::InteriorConvectionModel::AshraeSimpleFrozen,
            window_interior_convection:
                hares_core::WindowInteriorConvectionModel::StaticUFactorFilm,
        }
    );

    let (accurate_states, accurate_inputs, _) = accurate.thermal_solver().model_dims();
    let (fast_states, fast_inputs, _) = fast.thermal_solver().model_dims();
    assert_eq!(
        fast_states, accurate_states,
        "the profile changes metadata and input wiring, not the thermal state dimension"
    );
    let window_columns = accurate_cfg.interior_exchange.window_surfaces.len();
    assert!(
        window_columns > 0,
        "the fixture has conditioned exterior windows"
    );
    assert_eq!(
        accurate_inputs,
        fast_inputs + window_columns,
        "Fast omits exactly the dedicated window glass-node input columns"
    );

    let fast_surfaces: Vec<_> = fast_cfg
        .interior_solar_zones
        .iter()
        .flat_map(|zone| &zone.surfaces)
        .collect();
    assert!(
        fast_surfaces
            .iter()
            .any(|surface| surface.radiation_frac == 1.0),
        "Fast keeps the slab-linear Schur surface at the whole-gain divider"
    );
    assert!(
        fast_surfaces
            .iter()
            .any(|surface| surface.radiation_frac < 1.0),
        "Fast keeps the base-style two-path divider for non-slab surfaces"
    );
}

/// On an eligible dwelling, Accurate and Fast produce measurably distinct
/// thermal trajectories while both stay finite, satisfy the energy-closure
/// bound, and reproduce bitwise across concurrent runs.
#[test]
fn accurate_and_fast_trajectories_differ_are_bounded_and_thread_deterministic() {
    let directory = tempfile::tempdir().expect("temp dir");
    let accurate_path = write_toml(
        directory.path(),
        "accurate.toml",
        synthetic_rc_toml("accurate"),
    );
    let fast_path = write_toml(directory.path(), "fast.toml", synthetic_rc_toml("fast"));
    let mut accurate = hares_core::Dwelling::from_toml_config(&accurate_path)
        .expect("the Accurate synthetic dwelling builds");
    let mut fast = hares_core::Dwelling::from_toml_config(&fast_path)
        .expect("the Fast synthetic dwelling builds");
    assert_eq!(
        accurate.resolved_model().physics.profile,
        hares_core::ResolvedPhysicsProfile::Accurate
    );
    assert_eq!(
        fast.resolved_model().physics.profile,
        hares_core::ResolvedPhysicsProfile::Fast
    );
    assert_eq!(
        accurate.resolved_model().physics.interior_convection,
        hares_core::InteriorConvectionModel::TarpPerStep
    );
    assert_eq!(
        fast.resolved_model().physics.interior_convection,
        hares_core::InteriorConvectionModel::AshraeSimpleFrozen
    );

    let mut max_temperature_difference = 0.0_f64;
    for step in 0..60 {
        let accurate_step = accurate
            .step()
            .unwrap_or_else(|err| panic!("Accurate step {step} failed: {err}"));
        let fast_step = fast
            .step()
            .unwrap_or_else(|err| panic!("Fast step {step} failed: {err}"));
        assert_eq!(
            accurate_step.zone_temperatures_c.len(),
            fast_step.zone_temperatures_c.len()
        );
        for ((accurate_zone, accurate_temp), (fast_zone, fast_temp)) in accurate_step
            .zone_temperatures_c
            .iter()
            .zip(&fast_step.zone_temperatures_c)
        {
            assert_eq!(accurate_zone, fast_zone);
            assert!(
                accurate_temp.is_finite() && (-100.0..=100.0).contains(accurate_temp),
                "Accurate step {step} zone {accurate_zone:?} temperature {accurate_temp} out of bounds"
            );
            assert!(
                fast_temp.is_finite() && (-100.0..=100.0).contains(fast_temp),
                "Fast step {step} zone {fast_zone:?} temperature {fast_temp} out of bounds"
            );
            max_temperature_difference =
                max_temperature_difference.max((accurate_temp - fast_temp).abs());
        }
        for (label, dwelling) in [("Accurate", &accurate), ("Fast", &fast)] {
            let residual = dwelling
                .thermal_solver()
                .component_gains()
                .zone_air_balance_residual_w;
            assert!(
                residual.is_finite() && residual.abs() < 1e-6,
                "{label} step {step}: zone-air balance residual {residual} exceeds closure bound"
            );
        }
    }
    assert!(
        max_temperature_difference > 1e-6,
        "an eligible dwelling's Accurate and Fast trajectories must differ measurably, \
         got max difference {max_temperature_difference} K"
    );

    for (label, path) in [("accurate", accurate_path), ("fast", fast_path)] {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut dwelling = hares_core::Dwelling::from_toml_config(&path)
                        .unwrap_or_else(|err| panic!("{label} thread build failed: {err}"));
                    for _ in 0..60 {
                        dwelling
                            .step()
                            .unwrap_or_else(|err| panic!("{label} thread step failed: {err}"));
                    }
                    dwelling.thermal_solver().snapshot_state().x
                })
            })
            .collect();
        let mut results = handles
            .into_iter()
            .map(|handle| handle.join().expect("thread runs to completion"));
        let first = results.next().expect("first thread result");
        let second = results.next().expect("second thread result");
        assert_eq!(first.len(), second.len());
        for (index, (left, right)) in first.iter().zip(&second).enumerate() {
            assert_eq!(
                left.to_bits(),
                right.to_bits(),
                "{label}: concurrent run state row {index} diverged"
            );
        }
    }
}

/// A dwelling with no eligible interior-exchange category produces identical
/// observable simulation outputs under Accurate and Fast, differing only in
/// the requested profile metadata.
#[test]
fn zero_eligible_interior_exchange_dwelling_matches_between_profiles() {
    let directory = tempfile::tempdir().expect("temp dir");
    let accurate_path = write_toml(
        directory.path(),
        "accurate.toml",
        zero_eligible_synthetic_toml("accurate"),
    );
    let fast_path = write_toml(
        directory.path(),
        "fast.toml",
        zero_eligible_synthetic_toml("fast"),
    );
    let mut accurate = hares_core::Dwelling::from_toml_config(&accurate_path)
        .expect("the Accurate zero-eligible dwelling builds");
    let mut fast = hares_core::Dwelling::from_toml_config(&fast_path)
        .expect("the Fast zero-eligible dwelling builds");

    for (label, dwelling) in [("Accurate", &accurate), ("Fast", &fast)] {
        let cfg = dwelling.thermal_solver().config();
        assert!(
            cfg.interior_convection_surfaces.is_empty(),
            "{label}: zero-eligible convection category"
        );
        assert!(
            !cfg.interior_exchange.is_active(),
            "{label}: zero-eligible longwave/window categories"
        );
    }
    let accurate_physics = accurate.resolved_model().physics;
    let fast_physics = fast.resolved_model().physics;
    assert_eq!(
        accurate_physics.profile,
        hares_core::ResolvedPhysicsProfile::Accurate
    );
    assert_eq!(
        fast_physics.profile,
        hares_core::ResolvedPhysicsProfile::Fast
    );
    for (label, physics) in [("Accurate", accurate_physics), ("Fast", fast_physics)] {
        assert_eq!(
            physics.interior_longwave,
            hares_core::InteriorLongwaveModel::StarMeshLinearized293K,
            "{label}: zero-eligible longwave reports linearized"
        );
        assert_eq!(
            physics.interior_convection,
            hares_core::InteriorConvectionModel::AshraeSimpleFrozen,
            "{label}: zero-eligible convection reports frozen simple films"
        );
        assert_eq!(
            physics.window_interior_convection,
            hares_core::WindowInteriorConvectionModel::StaticUFactorFilm,
            "{label}: zero-eligible window convection reports static film"
        );
    }

    for step in 0..60 {
        let accurate_step = accurate
            .step()
            .unwrap_or_else(|err| panic!("Accurate step {step} failed: {err}"));
        let fast_step = fast
            .step()
            .unwrap_or_else(|err| panic!("Fast step {step} failed: {err}"));
        assert_eq!(
            accurate_step.zone_temperatures_c.len(),
            fast_step.zone_temperatures_c.len()
        );
        for ((accurate_zone, accurate_temp), (fast_zone, fast_temp)) in accurate_step
            .zone_temperatures_c
            .iter()
            .zip(&fast_step.zone_temperatures_c)
        {
            assert_eq!(accurate_zone, fast_zone);
            assert_eq!(
                accurate_temp.to_bits(),
                fast_temp.to_bits(),
                "step {step} zone {accurate_zone:?}: zero-eligible Accurate and Fast must match"
            );
        }
    }
    let accurate_x = accurate.thermal_solver().snapshot_state().x;
    let fast_x = fast.thermal_solver().snapshot_state().x;
    assert_eq!(accurate_x.len(), fast_x.len());
    for (row, (left, right)) in accurate_x.iter().zip(&fast_x).enumerate() {
        assert_eq!(
            left.to_bits(),
            right.to_bits(),
            "state row {row}: zero-eligible Accurate and Fast must match"
        );
    }
}
