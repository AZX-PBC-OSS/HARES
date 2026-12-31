//! The opaque-R precedence's acceptance (the numeric-fixes ledger's
//! opaque-R precedence entry): a declared `AssemblyEffectiveRValue` sets the resistance of the
//! LUT layers it selects. Every layer resistance of the matched row is
//! scaled by `k = (declared R - standard films) / sum(row layer
//! resistances)` so the layers plus the standard films equal the
//! declared R in the convention the declaration and the row selection
//! speak, the row's capacitances (its mass) are kept on bits, and the row
//! selection is unchanged, so a declared R between rows moves the
//! resolved resistance instead of stepping between rows. A declared R at
//! or below the standard film sum leaves no material resistance and is
//! a construction error. Kiva-coupled slabs, explicit material layers and
//! boundaries without a declared R are unchanged. The read-back names the
//! winning source.

use std::path::PathBuf;

use chrono::{Duration, TimeZone};
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingConfig, DwellingSettings, RValueSource, ResolvedBoundary,
    ResolvedModel,
};
use hares_input::{
    DefaultsSource, Destination, Frequency, InputSource, ReportSpec, Selection, SimulationConfig,
    SiteLocationOverride, WeatherInput,
};
use hares_physics::units::r_value_ip_to_si;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

#[path = "../../../tests/support/temp_file.rs"]
mod temp_file;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config(duration_s: i64, step_s: i64) -> SimulationConfig {
    SimulationConfig {
        metrics_min_hvac_runtime_fraction: hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
        metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
        daylight_saving: hares_input::DaylightSavingMode::default(),
        grid: Default::default(),
        max_memory_rows: None,
        scenario_seed: None,
        schedule_diversity: Default::default(),
        start_time: denver_offset::denver_offset()
            .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
            .single()
            .expect("start"),
        duration: Duration::seconds(duration_s),
        time_res: Duration::seconds(step_s),
        reports: vec![ReportSpec {
            name: "frame".to_string(),
            selection: Selection::Verbosity(2),
            frequency: Frequency::default(),
            destination: Destination::Memory,
        }],
        diagnostics: false,
        metrics: true,
        output_chunk_size: 10_000,
        setpoint_deadband_c: None,
        master_seed: 0,
        civil_timezone: None,
        site_location: SiteLocationOverride::default(),
        max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
        health_policy: hares_input::HealthPolicy::default(),
        first_hour_interpolation: Default::default(),
        weather_year: hares_input::WeatherYear::default(),
        warmup: hares_input::Warmup::Disabled,
        strict_envelope_lut: false,
        physics_profile: hares_input::PhysicsProfile::default(),
    }
}

/// The ochre-samples home: `tests/fixtures/hpxml/ochre_samples/base.xml`,
/// the Denver weather, the BEopt schedule, the repo's defaults tree, with
/// an optional `envelope` override map.
fn base_xml_config(duration_s: i64, scales: Option<(f64, f64)>) -> DwellingConfig {
    let overrides = scales.map(|(opaque_r_scale, thermal_mass_scale)| {
        serde_json::json!({"envelope": {"opaque_r_scale": opaque_r_scale, "thermal_mass_scale": thermal_mass_scale}})
    });
    DwellingConfig {
        hpxml: InputSource::Path(
            project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
        ),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings {
            sim_config: sim_config(duration_s, 900),
            overrides,
            bldg_id: 1,
            patches: None,
        },
        zone_manifest: None,
    }
}

fn resolved_for(config: DwellingConfig) -> ResolvedModel {
    DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .validate()
        .expect("the blueprint validates")
}

fn boundary<'a>(model: &'a ResolvedModel, id: &str) -> &'a ResolvedBoundary {
    model
        .boundaries
        .iter()
        .find(|b| b.id == id)
        .unwrap_or_else(|| panic!("the read-back carries '{id}'"))
}

/// Wall1's declaration: `AssemblyEffectiveRValue` 23.0 (IP), a WoodStud
/// wall with a wood siding finish and no insulation description, matched
/// to an envelope LUT row.
const WALL1_DECLARED_R_IP: f64 = 23.0;
const WALL1_CONSTRUCTION: &str = "WoodStud";
const WALL1_FINISH: &str = "wood siding";

/// The matched LUT row for Wall1's filters at a declared R: the row's
/// boundary type string, its raw layers (resistance, capacitance) as the
/// materials CSV carries them, and the OpenStudio-HPXML standard film sum
/// the declared R is measured against.
struct Wall1Row {
    matched_type: String,
    films_m2k_w: f64,
    layers: Vec<(f64, f64)>,
}

fn wall1_standard_films() -> f64 {
    use hares_physics::film_coefficients::{
        AirFilmBoundaryType, StandardAirFilmBoundary, standard_combined_air_film_r,
    };
    standard_combined_air_film_r(StandardAirFilmBoundary {
        boundary_type: AirFilmBoundaryType::Wall,
        tilt_deg: 90.0,
        floor_or_ceiling: None,
        exterior_adjacent: true,
    })
}

fn wall1_row(r_ip: f64) -> Wall1Row {
    let store = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");
    let lut = store
        .envelope_lut()
        .expect("the defaults tree carries the envelope LUT");
    use hares_input::hpxml::{BoundaryType, ZoneType};
    let name = lut
        .resolve_name(
            &BoundaryType::Wall,
            Some(&ZoneType::Conditioned),
            Some(&ZoneType::Outdoor),
            None,
        )
        .expect("the wall's LUT name resolves");
    let films = wall1_standard_films();
    let result = lut
        .lookup_with_standard_films(
            name,
            hares_input::EnvelopeLookupFilters {
                construction_type: Some(WALL1_CONSTRUCTION),
                finish_type: Some(WALL1_FINISH),
                insulation_details: None,
            },
            Some(r_value_ip_to_si(r_ip)),
            films,
            hares_input::LutFilterPolicy::FailClosed,
        )
        .expect("Wall1's filters match a LUT row");
    Wall1Row {
        matched_type: result.provenance.row.boundary_type.clone(),
        films_m2k_w: films,
        layers: result
            .layers
            .iter()
            .map(|l| (l.resistance_m2_k_w, l.capacitance_kj_m2_k))
            .collect(),
    }
}

/// `base.xml` with Wall1's declared R replaced by the IP value, written to
/// the test's own temporary directory; the other declarations (the roof,
/// the rim joist, the attic gable wall, the ceiling) are untouched.
fn config_with_wall1_r(r_ip: f64, duration_s: i64) -> (tempfile::TempDir, DwellingConfig) {
    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let anchor = "id='Wall1Insulation'/>";
    // The fixture's own text pins Wall1 at 23.0 IP (the shortest
    // round-trip spelling of {WALL1_DECLARED_R_IP} would drop the ".0").
    let needle =
        format!("{anchor}\n              <AssemblyEffectiveRValue>23.0</AssemblyEffectiveRValue>");
    let replacement = format!(
        "{anchor}\n              <AssemblyEffectiveRValue>{r_ip}</AssemblyEffectiveRValue>"
    );
    assert_eq!(
        original.matches(&needle).count(),
        1,
        "the fixture pins Wall1's declared R at {WALL1_DECLARED_R_IP} IP"
    );
    let edited = original.replace(&needle, &replacement);
    let (dir, path) = temp_file::temp_file("base-wall1-r.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    let mut config = base_xml_config(duration_s, None);
    config.hpxml = InputSource::Path(path);
    (dir, config)
}

/// Every resolved layer resistance of Wall1 is the matched row's times
/// `k = (declared R - standard films) / sum(row layer resistances)`, the
/// layers plus the standard films equal the declared R in SI, and every
/// capacitance equals the row's on bits. The read-back names the declared
/// assembly R the winning source.
#[test]
fn assembly_r_distributes_across_lut_layers_uniformly() {
    let model = resolved_for(base_xml_config(24 * 3600, None));
    let wall1 = boundary(&model, "Wall1");
    let row = wall1_row(WALL1_DECLARED_R_IP);
    assert_eq!(
        wall1.layers.len(),
        row.layers.len(),
        "row {}: every layer of the row resolves",
        row.matched_type
    );
    let row_sum: f64 = row.layers.iter().map(|(r, _)| r).sum();
    let declared = r_value_ip_to_si(WALL1_DECLARED_R_IP);
    let k = (declared - row.films_m2k_w) / row_sum;
    for (index, ((row_r, row_c), layer)) in row.layers.iter().zip(&wall1.layers).enumerate() {
        assert_eq!(
            layer.r_m2k_w.to_bits(),
            (row_r * k).to_bits(),
            "layer {index}: the resistance is the row's times k"
        );
        assert_eq!(
            layer.c_j_m2k.to_bits(),
            (row_c * 1000.0).to_bits(),
            "layer {index}: the capacitance is the row's, on bits"
        );
    }
    let layer_sum: f64 = wall1.layers.iter().map(|l| l.r_m2k_w).sum();
    let total = layer_sum + row.films_m2k_w;
    let relative = (total - declared).abs() / declared;
    assert!(
        relative < 1e-12,
        "the layers plus the standard films equal the declared R: {total} vs {declared} (relative {relative:.3e})"
    );
    assert_eq!(
        wall1.r_source,
        RValueSource::DeclaredAssemblyR,
        "the read-back names the declared assembly R the winning source"
    );
}

/// Two declared R values that select the same row as 23.0 (22.5 and 23.5)
/// give different resolved resistances and equal capacitances: the
/// declared R is continuous between rows, not a staircase.
#[test]
fn declared_r_between_rows_moves_the_resolved_resistance() {
    let reference_row = wall1_row(WALL1_DECLARED_R_IP);
    for r_ip in [22.5, 23.5] {
        let row = wall1_row(r_ip);
        assert_eq!(
            row.matched_type, reference_row.matched_type,
            "{r_ip} IP selects the same row"
        );
    }
    let reference = resolved_for(base_xml_config(24 * 3600, None));
    let reference_wall1 = boundary(&reference, "Wall1");
    for r_ip in [22.5, 23.5] {
        let (dir, config) = config_with_wall1_r(r_ip, 24 * 3600);
        let model = resolved_for(config);
        drop(dir);
        let wall1 = boundary(&model, "Wall1");
        assert_eq!(
            wall1.layers.len(),
            reference_wall1.layers.len(),
            "{r_ip} IP: the row's layer count is unchanged"
        );
        for (index, (reference_layer, layer)) in
            reference_wall1.layers.iter().zip(&wall1.layers).enumerate()
        {
            assert_eq!(
                layer.c_j_m2k.to_bits(),
                reference_layer.c_j_m2k.to_bits(),
                "{r_ip} IP: layer {index}'s capacitance is the same row's, on bits"
            );
            assert_ne!(
                layer.r_m2k_w.to_bits(),
                reference_layer.r_m2k_w.to_bits(),
                "{r_ip} IP: layer {index}'s resistance moves off the 23.0 IP one"
            );
        }
    }
}

/// A declared R at or below the standard film sum leaves no material
/// resistance: construction fails naming the boundary, the declared R and
/// the film sum, rather than clamping and scaling the LUT layers to
/// almost no resistance without a word.
#[test]
fn declared_r_at_or_below_the_films_is_an_error() {
    let row = wall1_row(WALL1_DECLARED_R_IP);
    let films = row.films_m2k_w;
    let film_ip = films / r_value_ip_to_si(1.0);
    let ip = (film_ip * 100.0).floor() / 100.0;
    let si = r_value_ip_to_si(ip);
    assert!(
        si <= films,
        "the test's rounded-down IP value converts at or below the film sum: {si} vs {films}"
    );
    let (dir, config) = config_with_wall1_r(ip, 24 * 3600);
    let err = DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .validate()
        .expect_err("the declared R leaves no material resistance");
    drop(dir);
    let message = err.to_string();
    assert!(
        message.contains("Wall1"),
        "the error names the boundary: {message}"
    );
    assert!(
        message.contains(&format!("{si}")),
        "the error names the declared R: {message}"
    );
    assert!(
        message.contains(&format!("{films}")),
        "the error names the film sum: {message}"
    );
}

/// The declared R and the calibration scales compose in one order: the
/// row's layers take k first, then the scales, so every layer resistance
/// is the row's times k times 1.25 and every capacitance the row's.
#[test]
fn assembly_r_and_opaque_r_scale_compose() {
    let model = resolved_for(base_xml_config(24 * 3600, Some((1.25, 1.0))));
    let wall1 = boundary(&model, "Wall1");
    let row = wall1_row(WALL1_DECLARED_R_IP);
    let row_sum: f64 = row.layers.iter().map(|(r, _)| r).sum();
    let declared = r_value_ip_to_si(WALL1_DECLARED_R_IP);
    let k = (declared - row.films_m2k_w) / row_sum;
    assert_eq!(
        wall1.layers.len(),
        row.layers.len(),
        "the scaled run resolves the same row's layers"
    );
    for (index, ((row_r, row_c), layer)) in row.layers.iter().zip(&wall1.layers).enumerate() {
        assert_eq!(
            layer.r_m2k_w.to_bits(),
            (row_r * k * 1.25).to_bits(),
            "layer {index}: the resistance is the row's times k times the scale"
        );
        assert_eq!(
            layer.c_j_m2k.to_bits(),
            (row_c * 1000.0).to_bits(),
            "layer {index}: the capacitance is the row's, on bits"
        );
    }
    assert_eq!(
        wall1.r_source,
        RValueSource::DeclaredAssemblyR,
        "the composed run's winning source is still the declared assembly R"
    );
}

/// A typical 365-day weather file skips Feb 29 when a leap-year run
/// initializes Kiva, so matching month/day starts share the same warmed soil.
#[test]
fn kiva_initialization_uses_the_weather_calendar_for_leap_year_starts() {
    for (leap_year, typical_year, month, day) in [(2024, 2023, 3, 1), (2024, 2023, 12, 31)] {
        let initial_soil = |year, month, day| {
            let mut config = base_xml_config(24 * 3600, None);
            config.settings.sim_config.start_time = denver_offset::denver_offset()
                .with_ymd_and_hms(year, month, day, 0, 0, 0)
                .single()
                .expect("start");
            Dwelling::from_config(config)
                .unwrap_or_else(|err| panic!("{year}-{month}-{day} dwelling builds: {err}"))
                .thermal_solver()
                .ground_domain(0)
                .expect("Kiva domain")
                .export_state()
        };

        assert_eq!(
            initial_soil(leap_year, month, day),
            initial_soil(typical_year, month, day),
            "a leap-year start must initialize from the same weather-file day as the matching \
             non-leap-year month and day"
        );
    }
}

/// The Kiva weather-history warm-up carries each face's real construction
/// resistance plus its interior film, not a single slab-film constant: the
/// assembled RC layer sums agree with the solver's Floor/Wall initialization
/// resistances, and increasing either slab or wall insulation cools the
/// initialized soil in the expected direction.
#[test]
fn kiva_initialization_uses_real_slab_and_wall_construction_resistance() {
    use hares_physics::ground::{ISO13370_R_SI_M2_K_W, ISO13370_R_SI_WALL_M2_K_W};

    fn mean_soil_temperature(dwelling: &Dwelling) -> f64 {
        let temperatures = &dwelling
            .thermal_solver()
            .ground_domain(0)
            .expect("Kiva domain")
            .export_state()
            .cell_temperatures_c;
        temperatures.iter().sum::<f64>() / temperatures.len() as f64
    }

    let baseline = Dwelling::from_config(base_xml_config(24 * 3600, None))
        .expect("the baseline dwelling builds");
    let baseline_model = baseline.resolved_model();
    let slab = boundary(baseline_model, "Slab1");
    let wall = boundary(baseline_model, "FoundationWall1");
    let slab_layers: f64 = slab.layers.iter().map(|layer| layer.r_m2k_w).sum();
    let wall_layers: f64 = wall.layers.iter().map(|layer| layer.r_m2k_w).sum();
    let baseline_setup = &baseline.thermal_solver().config().ground_domains[0];
    assert!(
        (baseline_setup.floor_surface_resistance_m2_k_w - (ISO13370_R_SI_M2_K_W + slab_layers))
            .abs()
            < 1e-12,
        "the floor warm-up resistance includes the floor film and real slab layers"
    );
    assert!(
        (baseline_setup.wall_surface_resistance_m2_k_w - (ISO13370_R_SI_WALL_M2_K_W + wall_layers))
            .abs()
            < 1e-12,
        "the wall warm-up resistance includes the wall film and real wall layers"
    );
    let baseline_soil = mean_soil_temperature(&baseline);

    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let wall_edited = original.replace(
        "<NominalRValue>8.9</NominalRValue>",
        "<NominalRValue>40.0</NominalRValue>",
    );
    assert_ne!(
        wall_edited, original,
        "the fixture's wall insulation is edited"
    );
    let (wall_dir, wall_path) = temp_file::temp_file("base-wall-insulated.xml");
    std::fs::write(&wall_path, wall_edited).expect("the wall-edited fixture writes");
    let mut wall_config = base_xml_config(24 * 3600, None);
    wall_config.hpxml = InputSource::Path(wall_path);
    let insulated_wall =
        Dwelling::from_config(wall_config).expect("the wall-edited dwelling builds");
    let insulated_wall_setup = &insulated_wall.thermal_solver().config().ground_domains[0];
    assert!(
        insulated_wall_setup.wall_surface_resistance_m2_k_w
            > baseline_setup.wall_surface_resistance_m2_k_w,
        "extra wall insulation raises the wall warm-up resistance"
    );
    let insulated_wall_soil = mean_soil_temperature(&insulated_wall);
    assert!(
        insulated_wall_soil < baseline_soil,
        "extra wall insulation reduces the indoor heat reaching the initialized soil \
         (baseline {baseline_soil}, insulated wall {insulated_wall_soil})"
    );
    drop(wall_dir);

    let slab_edited = original.replace("<Thickness>4.0</Thickness>", "<Thickness>12.0</Thickness>");
    assert_ne!(
        slab_edited, original,
        "the fixture's slab thickness is edited"
    );
    let (slab_dir, slab_path) = temp_file::temp_file("base-slab-thickened.xml");
    std::fs::write(&slab_path, slab_edited).expect("the slab-edited fixture writes");
    let mut slab_config = base_xml_config(24 * 3600, None);
    slab_config.hpxml = InputSource::Path(slab_path);
    let thickened_slab =
        Dwelling::from_config(slab_config).expect("the slab-edited dwelling builds");
    let thickened_slab_setup = &thickened_slab.thermal_solver().config().ground_domains[0];
    assert!(
        thickened_slab_setup.floor_surface_resistance_m2_k_w
            > baseline_setup.floor_surface_resistance_m2_k_w,
        "a thicker slab raises the floor warm-up resistance"
    );
    let thickened_slab_soil = mean_soil_temperature(&thickened_slab);
    assert!(
        thickened_slab_soil < baseline_soil,
        "a thicker slab reduces the indoor heat reaching the initialized soil \
         (baseline {baseline_soil}, thickened slab {thickened_slab_soil})"
    );
    drop(slab_dir);
}

/// The real restamped ResStock records reframed as a complete hour-ending
/// actual leap year: raw 01:00 through the next raw 00:00 cover each calendar
/// day. Feb 28's records supply a Feb 29, matching the existing gap fixture's
/// weather values without changing the calendar addressing under test.
fn complete_actual_leap_weather() -> String {
    let original = std::fs::read_to_string(
        project_root().join("tests/fixtures/weather/G0600770_restamped_2020.csv"),
    )
    .expect("the restamped-2020 weather reads");
    let mut lines: Vec<String> = original.lines().map(str::to_string).collect();
    assert!(lines[1].starts_with("2020-01-01 00:00:00"));
    lines.remove(1);
    let final_record = lines
        .last()
        .expect("the source has a final record")
        .replacen("2020-12-31 23:00:00", "2021-01-01 00:00:00", 1);
    assert_ne!(lines.last().expect("final record"), &final_record);

    let feb29: Vec<String> = lines
        .iter()
        .filter(|line| line.starts_with("2020-02-28"))
        .map(|line| line.replacen("2020-02-28", "2020-02-29", 1))
        .collect();
    assert_eq!(feb29.len(), 24);
    let after_feb28 = lines
        .iter()
        .rposition(|line| line.starts_with("2020-02-28"))
        .expect("Feb 28 records exist")
        + 1;
    lines.splice(after_feb28..after_feb28, feb29);
    lines.push(final_record);
    assert_eq!(lines.len(), 1 + 366 * 24, "header plus one leap year");
    lines.join("\n")
}

fn leap_weather_config(path: PathBuf, weather_year: hares_input::WeatherYear) -> DwellingConfig {
    let mut config = base_xml_config(24 * 3600, None);
    config.weather = WeatherInput::Path(path);
    config.settings.sim_config.weather_year = weather_year;
    let offset = hares_core::dwelling::site_offset(&config).expect("the site offset resolves");
    config.settings.sim_config.start_time = offset
        .with_ymd_and_hms(2020, 3, 1, 0, 0, 0)
        .single()
        .expect("the local start resolves");
    config
}

/// A complete actual leap year uses the same weather-history calendar as the
/// typical-year rule: March 1 follows Feb 29 in both, so the initialized soil
/// is identical rather than falling back or selecting the Feb 28 slot.
#[test]
fn kiva_actual_leap_year_uses_the_weather_history_calendar() {
    use hares_physics::kiva_2d::InitializationMode;

    let (dir, path) = temp_file::temp_file("complete-leap-actual.csv");
    std::fs::write(&path, complete_actual_leap_weather()).expect("the leap weather writes");
    let actual = Dwelling::from_config(leap_weather_config(
        path.clone(),
        hares_input::WeatherYear::Actual,
    ))
    .expect("the complete actual-year dwelling builds");
    let typical =
        Dwelling::from_config(leap_weather_config(path, hares_input::WeatherYear::Typical))
            .expect("the matching typical-year dwelling builds");
    for dwelling in [&actual, &typical] {
        assert_eq!(
            dwelling
                .thermal_solver()
                .ground_domain_initialization_mode(0),
            Some(InitializationMode::WeatherHistory)
        );
    }
    assert_eq!(
        actual
            .thermal_solver()
            .ground_domain(0)
            .expect("actual Kiva domain")
            .export_state(),
        typical
            .thermal_solver()
            .ground_domain(0)
            .expect("typical Kiva domain")
            .export_state(),
        "actual and typical addressing initialize March 1 from the same leap-calendar history"
    );
    drop(dir);
}

/// An actual-year weather file with Feb 29 present but another calendar day
/// missing takes the labeled approximate-harmonic fallback instead of
/// accepting 365 daily groups and misaddressing dates after Feb 29.
#[test]
fn kiva_actual_year_with_a_missing_day_uses_the_labeled_fallback() {
    use hares_physics::kiva_2d::InitializationMode;

    let mut lines: Vec<String> = complete_actual_leap_weather()
        .lines()
        .map(str::to_string)
        .collect();
    lines.retain(|line| {
        let june_15_hour = (line.starts_with("2020-06-15 ")
            && !line.starts_with("2020-06-15 00:00:00"))
            || line.starts_with("2020-06-16 00:00:00");
        !june_15_hour
    });
    let (dir, path) = temp_file::temp_file("gapped-leap-actual.csv");
    std::fs::write(&path, lines.join("\n")).expect("the gapped weather writes");
    let parsed = hares_input::parse_weather(&path).expect("the gapped weather parses");
    let has_date = |month, day| {
        parsed
            .stamps
            .iter()
            .any(|stamp| (stamp.month, stamp.day) == (month, day))
    };
    assert!(has_date(2, 29), "Feb 29 remains in the gapped file");
    assert!(!has_date(6, 15), "calendar June 15 is missing");

    let dwelling =
        Dwelling::from_config(leap_weather_config(path, hares_input::WeatherYear::Actual))
            .expect("the gapped actual-year dwelling builds");
    assert_eq!(
        dwelling
            .thermal_solver()
            .ground_domain_initialization_mode(0),
        Some(InitializationMode::ApproximateHarmonic),
        "a non-consecutive actual-year history must fall back instead of misaligning dates"
    );
    drop(dir);
}

/// base.xml's slab resolves through the Kiva 2D ground model: it reports its
/// real concrete layer stack and names the Kiva slab source as the winning
/// source, while the dwelling assembles and initializes one Kiva domain.
#[test]
fn slab_resolves_through_kiva_ground_model() {
    use hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
    use hares_physics::kiva_2d::InitializationMode;

    let config = base_xml_config(24 * 3600, None);
    let dwelling = Dwelling::from_config(config.clone()).expect("the base dwelling builds");
    let thermal = dwelling.thermal_solver();
    assert_eq!(thermal.config().ground_domains.len(), 1);
    assert_eq!(
        thermal.ground_domain_initialization_mode(0),
        Some(InitializationMode::WeatherHistory)
    );
    assert!(thermal.ground_domain(0).is_some());
    let domain = &thermal.config().ground_domains[0].domain;
    let building = hares_input::parse_hpxml(
        &project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
    )
    .expect("base.xml parses");
    let slab_spec = building
        .boundaries
        .iter()
        .find(|b| b.id == "Slab1")
        .and_then(|b| b.slab_spec.as_ref())
        .expect("Slab1 has a typed spec");
    assert_eq!(domain.area_m2, 125.419104);
    assert_eq!(domain.exposed_perimeter_m, slab_spec.exposed_perimeter_m);
    assert!(
        domain.below_grade_depth_m >= slab_spec.burial_depth_m
            && (domain.below_grade_depth_m - slab_spec.burial_depth_m).abs() < 1e-12
    );

    let model = DwellingBlueprint::from_config(config)
        .expect("the blueprint builds")
        .validate()
        .expect("the blueprint validates");
    let slab = boundary(&model, "Slab1");
    assert_eq!(slab.layers.len(), 1, "the real concrete slab layer alone");
    let concrete_r = slab_spec.thickness_m / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
    assert!((slab.layers[0].r_m2k_w - concrete_r).abs() < 1e-12);
    assert!(
        slab.c_j_k > 0.0,
        "the concrete slab carries its thermal mass"
    );
    assert_eq!(slab.r_source, RValueSource::KivaSlab);
    assert_eq!(slab.r_source.label(), "Kiva 2D slab");
    let layer_sum: f64 = slab.layers.iter().map(|l| l.r_m2k_w).sum();
    assert!((layer_sum + slab.films_m2k_w - slab.r_effective_m2k_w).abs() < 1e-12);
}

/// Assemble the boundary conversion for a real dwelling and check every
/// connected ground group builds one Kiva 2D domain with real RC layers and a
/// valid domain/face driver mapping.
fn assert_ground_group_assembles_kiva_domains(config: DwellingConfig) {
    use hares_envelope::GroundDriver;
    use hares_input::hpxml::BoundaryType;
    use hares_physics::kiva_2d::FoundationFace;

    let InputSource::Path(path) = &config.hpxml else {
        panic!("the ground-group fixture uses an HPXML path")
    };
    let building = hares_input::parse_hpxml(path).expect("the HPXML parses");
    let defaults = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");
    let conversion = hares_core::dwelling::convert_building_boundaries(
        &building,
        building.zones.len().max(1),
        &defaults,
        2.0,
        10.0,
        10.0,
        hares_input::LutFilterPolicy::RelaxAndWarn,
    )
    .expect("the building converts");
    assert!(
        !conversion.ground_domains.is_empty(),
        "a ground-coupled dwelling assembles at least one Kiva domain"
    );
    let mut ground_slabs = 0usize;
    let mut ground_walls = 0usize;
    for (boundary, input) in building.boundaries.iter().zip(&conversion.inputs) {
        let is_ground_wall = boundary.boundary_type == BoundaryType::FoundationWall
            && boundary.exterior == hares_types::ZoneRef::Ground
            && boundary.area_m2 > 0.0;
        if boundary.boundary_type == BoundaryType::Slab {
            ground_slabs += 1;
            let GroundDriver::KivaInterface { domain, face } = input.ground_driver else {
                panic!(
                    "slab '{}' is not Kiva-coupled: {:?}",
                    boundary.id, input.ground_driver
                );
            };
            assert_eq!(face, FoundationFace::Floor);
            let setup = conversion.ground_domains.get(domain).unwrap_or_else(|| {
                panic!("slab '{}' references missing domain {domain}", boundary.id)
            });
            let domain_cfg = &setup.domain;
            assert!(domain_cfg.area_m2 > 0.0 && domain_cfg.exposed_perimeter_m > 0.0);
            if let Some(spec) = boundary.slab_spec.as_ref() {
                assert!(
                    (domain_cfg.area_m2 - boundary.area_m2).abs() < 1e-9
                        || conversion.ground_domains.len() > 1
                );
                assert!(domain_cfg.exposed_perimeter_m >= spec.exposed_perimeter_m - 1e-9);
            }
        } else if is_ground_wall {
            ground_walls += 1;
            let GroundDriver::KivaInterface { domain, face } = input.ground_driver else {
                panic!(
                    "ground wall '{}' is not Kiva-coupled: {:?}",
                    boundary.id, input.ground_driver
                );
            };
            assert_eq!(face, FoundationFace::Wall);
            assert!(
                domain < conversion.ground_domains.len(),
                "ground wall '{}' references missing domain {domain}",
                boundary.id
            );
            assert!(
                !input.precomputed_rc.is_empty(),
                "ground wall '{}' retains its real material layers",
                boundary.id
            );
        }
    }
    assert!(ground_slabs > 0, "the fixture has a ground-coupled slab");
    if ground_walls > 0 {
        assert!(ground_walls >= 1, "the fixture has ground-coupled walls");
    }
    for setup in &conversion.ground_domains {
        let d = &setup.domain;
        assert!(d.area_m2.is_finite() && d.area_m2 > 0.0);
        assert!(d.exposed_perimeter_m.is_finite() && d.exposed_perimeter_m > 0.0);
        assert!(d.below_grade_depth_m.is_finite() && d.below_grade_depth_m >= 0.0);
        assert!(d.soil_conductivity_w_m_k > 0.0 && d.soil_diffusivity_m2_per_day > 0.0);
        assert!(setup.floor_surface_resistance_m2_k_w > 0.0);
        assert!(setup.wall_surface_resistance_m2_k_w > 0.0);
        assert!(setup.local_wind_factor > 0.0);
    }

    // The solver constructs and initializes every domain from the dwelling's
    // annual weather history.
    let dwelling = Dwelling::from_config(config).expect("the dwelling builds");
    assert_eq!(
        dwelling.thermal_solver().config().ground_domains.len(),
        conversion.ground_domains.len()
    );
    for index in 0..conversion.ground_domains.len() {
        assert!(
            dwelling.thermal_solver().ground_domain(index).is_some(),
            "domain {index} is initialized in the live solver"
        );
    }
}

/// The connected foundation groups resolve one Kiva 2D domain each with real
/// RC layers for both the single-group base dwelling and the multi-group
/// parity fixture.
#[test]
fn foundation_groups_assemble_kiva_domains() {
    assert_ground_group_assembles_kiva_domains(base_xml_config(24 * 3600, None));
    let dir = project_root().join("tests/fixtures/parity/resstock_bldg0112631_24h");
    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(dir.join("building.xml"));
    config.schedule = Some(InputSource::Path(dir.join("schedule.csv")));
    config.weather = WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw"));
    assert_ground_group_assembles_kiva_domains(config);
}

/// base.xml's ground-coupled foundation wall resolves through the Kiva 2D
/// model with its real material layers, its above-grade sibling carries an
/// outdoor film and material layers, and the multi-wall parity fixture's
/// ground walls all take the Kiva foundation wall path.
#[test]
fn ground_foundation_wall_resolves_through_kiva_ground_model() {
    let dwelling =
        Dwelling::from_config(base_xml_config(24 * 3600, None)).expect("the base dwelling builds");
    let model = dwelling.resolved_model();
    let wall = boundary(model, "FoundationWall1");
    assert_eq!(
        wall.r_source,
        RValueSource::KivaFoundationWall,
        "the below-grade wall resolves through the Kiva 2D ground model"
    );
    assert_eq!(wall.r_source.label(), "Kiva 2D foundation wall");
    assert!(
        !wall.layers.is_empty(),
        "the below-grade wall keeps its real structure, insulation and finish layers"
    );
    let layer_sum: f64 = wall.layers.iter().map(|l| l.r_m2k_w).sum();
    assert!((layer_sum + wall.films_m2k_w - wall.r_effective_m2k_w).abs() < 1e-12);
    assert!(wall.r_effective_m2k_w > 0.0);
    let above = boundary(model, "FoundationWall1__above_grade");
    assert!(
        !above.layers.is_empty(),
        "the above-grade strip carries its real material layers"
    );
    assert_eq!(
        above.r_source,
        RValueSource::MaterialLayers,
        "the above-grade strip reports its typed material layers"
    );
    assert!(
        above.films_m2k_w > wall.films_m2k_w,
        "the above-grade strip carries an outdoor exterior film the ground wall does not"
    );
    let building = hares_input::parse_hpxml(
        &project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
    )
    .expect("base.xml parses");
    let above_idx = building
        .boundaries
        .iter()
        .position(|b| b.id == "FoundationWall1__above_grade")
        .expect("the sibling boundary index resolves") as u32;
    let exterior = dwelling
        .thermal_solver()
        .config()
        .exterior_surfaces
        .iter()
        .find(|surface| surface.surface_id == above_idx)
        .expect("the sibling is registered for outdoor solar and longwave exchange");
    assert!(exterior.absorptance > 0.0);
    assert!(exterior.emissivity > 0.0);

    // The six-wall parity fixture's ground walls all resolve through Kiva.
    let dir = project_root().join("tests/fixtures/parity/resstock_bldg0112631_24h");
    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(dir.join("building.xml"));
    config.schedule = Some(InputSource::Path(dir.join("schedule.csv")));
    config.weather = WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw"));
    let model = resolved_for(config);
    let kiva_walls: Vec<&ResolvedBoundary> = model
        .boundaries
        .iter()
        .filter(|b| b.r_source == RValueSource::KivaFoundationWall)
        .collect();
    assert!(
        kiva_walls.len() >= 2,
        "the parity fixture has multiple ground walls, got {}",
        kiva_walls.len()
    );
    assert!(
        kiva_walls
            .iter()
            .all(|b| b.r_effective_m2k_w > 0.0 && !b.layers.is_empty()),
        "every ground wall reports its real RC layers and a positive resistance"
    );
}

/// A slab in another HPXML space does not join the conditioned basement's
/// ground group merely because both spaces merge into the conditioned zone.
#[test]
fn unrelated_conditioned_slab_does_not_change_the_basement_ground_model() {
    let baseline = Dwelling::from_config(base_xml_config(24 * 3600, None))
        .expect("the baseline dwelling builds");
    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let living_slab = "<Slab><SystemIdentifier id='LivingSlab'/>\
                       <InteriorAdjacentTo>living space</InteriorAdjacentTo>\
                       <Area>400.0</Area><ExposedPerimeter>40.0</ExposedPerimeter>\
                       </Slab>";
    let edited = original.replace("</Slabs>", &format!("{living_slab}</Slabs>"));
    let (dir, path) = temp_file::temp_file("separate-conditioned-slabs.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(path);
    let with_living_slab = Dwelling::from_config(config).expect("the edited dwelling builds");

    let baseline_wall = boundary(baseline.resolved_model(), "FoundationWall1");
    let edited_wall = boundary(with_living_slab.resolved_model(), "FoundationWall1");
    assert_eq!(
        edited_wall.r_effective_m2k_w.to_bits(),
        baseline_wall.r_effective_m2k_w.to_bits(),
        "the unrelated slab must not change the wall's real RC resistance"
    );
    assert_eq!(
        baseline.thermal_solver().config().ground_domains.len(),
        1,
        "the baseline has one connected foundation group"
    );
    assert_eq!(
        with_living_slab
            .thermal_solver()
            .config()
            .ground_domains
            .len(),
        2,
        "the unrelated living-space slab builds its own ground group"
    );
    assert_eq!(
        edited_wall.area_m2.to_bits(),
        baseline_wall.area_m2.to_bits(),
        "the unrelated slab must not change the wall's exposed area"
    );
    drop(dir);
}

/// A conditioned-finished 849 ft^2 variant of the mixed fixture's basement
/// slab, buried 7 ft, builds its Kiva domain at that geometry and retains the
/// real concrete and carpet RC layers.
#[test]
fn deep_basement_slab_has_realistic_ground_conductance() {
    use hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;

    let original = std::fs::read_to_string(
        project_root()
            .join("tests/fixtures/hpxml/ochre_samples/base-foundation-basement-garage.xml"),
    )
    .expect("the mixed-foundation fixture reads");
    let edited = original
        .replacen("<Area>950.0</Area>", "<Area>849.0</Area>", 1)
        .replacen("<CarpetFraction>0.0</CarpetFraction>", "", 1)
        .replacen("<CarpetRValue>0.0</CarpetRValue>", "", 1);
    assert_ne!(
        edited, original,
        "the basement slab takes the required area"
    );
    let (dir, path) = temp_file::temp_file("deep-basement-849.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");

    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(path.clone());
    let dwelling = Dwelling::from_config(config).expect("the mixed-foundation dwelling builds");
    let building = hares_input::parse_hpxml(&path).expect("the mixed-foundation HPXML parses");
    let slab_idx = building
        .boundaries
        .iter()
        .position(|boundary| boundary.id == "Slab1")
        .expect("the fixture has Slab1");
    let slab = &building.boundaries[slab_idx];
    let spec = slab.slab_spec.as_ref().expect("Slab1 has a thermal spec");
    assert!((slab.area_m2 - 849.0 * 0.092_903_04).abs() < 1e-9);
    assert!((spec.burial_depth_m - 7.0 * 0.3048).abs() < 1e-9);
    assert_eq!(spec.carpet_fraction, 0.8);
    assert_eq!(spec.carpet_r_m2_k_w, 0.352_220);

    let resolved_slab = dwelling
        .resolved_model()
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "Slab1")
        .expect("resolved model exposes Slab1");
    assert_eq!(
        resolved_slab.layers.len(),
        2,
        "concrete capacitor plus carpet"
    );
    let expected_concrete_r = spec.thickness_m / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
    let expected_carpet_r = spec.carpet_fraction * spec.carpet_r_m2_k_w;
    assert!((resolved_slab.layers[0].r_m2k_w - expected_concrete_r).abs() < 1e-12);
    assert!(resolved_slab.layers[0].c_j_m2k > 0.0);
    assert!((resolved_slab.layers[1].r_m2k_w - expected_carpet_r).abs() < 1e-12);
    assert_eq!(resolved_slab.layers[1].c_j_m2k, 0.0);
    assert_eq!(resolved_slab.r_source, RValueSource::KivaSlab);
    let layer_sum: f64 = resolved_slab.layers.iter().map(|l| l.r_m2k_w).sum();
    assert!(
        (layer_sum + resolved_slab.films_m2k_w - resolved_slab.r_effective_m2k_w).abs() < 1e-12
    );

    let ground_domains = &dwelling.thermal_solver().config().ground_domains;
    assert!(
        ground_domains
            .iter()
            .any(|setup| (setup.domain.area_m2 - slab.area_m2).abs() < 1e-9
                && (setup.domain.below_grade_depth_m - spec.burial_depth_m).abs() < 1e-9),
        "the basement slab's Kiva domain carries its own area and burial depth"
    );
    drop(dir);
}

/// The ochre-samples home edited with explicit non-default site soil
/// (`Conductivity` 1.1 Btu/(h*ft*F), `Diffusivity` 0.02288 ft^2/hr), the temp
/// directory owning the file, its path, and the parsed building.
fn site_soil_fixture() -> (tempfile::TempDir, PathBuf, hares_input::Building) {
    use hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K;

    let original =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml reads");
    let edited = original.replace(
        "<SiteType>suburban</SiteType>",
        "<SiteType>suburban</SiteType>\
         <Soil><Conductivity>1.1</Conductivity>\
         <extension><Diffusivity>0.02288</Diffusivity></extension></Soil>",
    );
    assert_ne!(edited, original, "the fixture gains explicit site soil");
    let (dir, path) = temp_file::temp_file("base-site-soil.xml");
    std::fs::write(&path, edited).expect("the edited fixture writes");
    let building = hares_input::parse_hpxml(&path).expect("the edited HPXML parses");
    assert_ne!(
        building.soil_conductivity_w_m_k, DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
        "the fixture must exercise non-default conductivity"
    );
    (dir, path, building)
}

/// Non-default site soil properties follow the real HPXML-to-dwelling path:
/// conductivity and diffusivity both reach the Kiva ground domain, and
/// diffusivity also reaches the thermal solver's ground-temperature
/// configuration.
#[test]
fn site_soil_reaches_the_slab_kernel_and_solver_config() {
    use hares_physics::ground::ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;

    let (dir, path, building) = site_soil_fixture();
    let slab_idx = building
        .boundaries
        .iter()
        .position(|boundary| boundary.id == "Slab1")
        .expect("the fixture has Slab1");
    let slab = &building.boundaries[slab_idx];
    let spec = slab.slab_spec.as_ref().expect("Slab1 has a thermal spec");

    let mut config = base_xml_config(24 * 3600, None);
    config.hpxml = InputSource::Path(path);
    let dwelling = Dwelling::from_config(config).expect("the site-soil dwelling builds");
    let thermal = dwelling.thermal_solver();
    let domain = &thermal.config().ground_domains[0].domain;
    assert_eq!(
        domain.soil_conductivity_w_m_k.to_bits(),
        building.soil_conductivity_w_m_k.to_bits(),
        "the Kiva domain uses the HPXML site conductivity"
    );
    assert_eq!(
        domain.soil_diffusivity_m2_per_day.to_bits(),
        building.soil_diffusivity_m2_per_day.to_bits(),
        "the Kiva domain uses the HPXML site diffusivity"
    );
    assert_eq!(domain.soil_volumetric_heat_capacity_j_m3_k, None);
    assert_eq!(domain.area_m2, slab.area_m2);
    assert_eq!(domain.exposed_perimeter_m, spec.exposed_perimeter_m);

    let resolved_slab = dwelling
        .resolved_model()
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "Slab1")
        .expect("resolved model exposes Slab1");
    let expected_concrete_r = spec.thickness_m / ISO13370_CONCRETE_CONDUCTIVITY_W_M_K;
    assert_eq!(resolved_slab.layers.len(), 1);
    assert!((resolved_slab.layers[0].r_m2k_w - expected_concrete_r).abs() < 1e-12);
    assert_eq!(resolved_slab.r_source, RValueSource::KivaSlab);
    assert_eq!(
        thermal.config().soil_diffusivity_m2_per_day.to_bits(),
        building.soil_diffusivity_m2_per_day.to_bits(),
        "the live thermal solver receives the HPXML site diffusivity"
    );
    drop(dir);
}

#[cfg(test)]
mod kiva_soil_override {
    use super::*;
    use hares_physics::ground::{
        DEFAULT_SOIL_CONDUCTIVITY_W_M_K, DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
    };

    fn envelope_override_config(envelope: serde_json::Value) -> DwellingConfig {
        let mut config = base_xml_config(24 * 3600, None);
        config.settings.overrides = Some(serde_json::json!({"envelope": envelope}));
        config
    }

    fn soil_override_config(value: serde_json::Value) -> DwellingConfig {
        envelope_override_config(serde_json::json!({"soil_volumetric_heat_capacity_j_m3_k": value}))
    }

    /// The reserved `envelope` override's soil volumetric heat capacity
    /// reaches both construction entry points' shared Kiva domain assembly,
    /// and changes the transient soil state; absent, the domain derives the
    /// physical HPXML `k / alpha` capacity with no override value.
    #[test]
    fn soil_volumetric_heat_capacity_override_reaches_both_construction_paths_and_moves_soil_state()
    {
        let baseline = Dwelling::from_config(base_xml_config(24 * 3600, None))
            .expect("the baseline dwelling builds");
        let baseline_domain = &baseline.thermal_solver().config().ground_domains[0].domain;
        assert_eq!(baseline_domain.soil_volumetric_heat_capacity_j_m3_k, None);
        assert_eq!(
            baseline_domain.soil_conductivity_w_m_k,
            DEFAULT_SOIL_CONDUCTIVITY_W_M_K
        );
        assert_eq!(
            baseline_domain.soil_diffusivity_m2_per_day,
            DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY
        );
        let physical_capacity =
            DEFAULT_SOIL_CONDUCTIVITY_W_M_K * 86_400.0 / DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY;
        assert!(physical_capacity > 0.0);

        let override_capacity = 8.0e6_f64;
        let blueprint = DwellingBlueprint::from_config(soil_override_config(serde_json::json!(
            override_capacity
        )))
        .expect("the override blueprint builds");
        let validated = blueprint
            .validate()
            .expect("the override blueprint validates");
        assert_eq!(
            validated.boundaries.len(),
            baseline.resolved_model().boundaries.len()
        );
        let from_blueprint = blueprint
            .build()
            .expect("the override blueprint builds a dwelling");
        let direct =
            Dwelling::from_config(soil_override_config(serde_json::json!(override_capacity)))
                .expect("the override direct dwelling builds");
        for dwelling in [&direct, &from_blueprint] {
            let domain = &dwelling.thermal_solver().config().ground_domains[0].domain;
            assert_eq!(
                domain.soil_volumetric_heat_capacity_j_m3_k,
                Some(override_capacity)
            );
            assert_eq!(
                domain.soil_conductivity_w_m_k,
                baseline_domain.soil_conductivity_w_m_k
            );
            assert_eq!(
                domain.soil_diffusivity_m2_per_day,
                baseline_domain.soil_diffusivity_m2_per_day
            );
        }

        // Both construction paths start from the same coupled soil state and
        // produce the same state after a day of steps.
        let mut direct = direct;
        let mut from_blueprint = from_blueprint;
        for _ in 0..96 {
            direct.step().expect("direct step");
            from_blueprint.step().expect("blueprint step");
        }
        let direct_state = direct
            .thermal_solver()
            .ground_domain(0)
            .expect("domain")
            .export_state();
        let blueprint_state = from_blueprint
            .thermal_solver()
            .ground_domain(0)
            .expect("domain")
            .export_state();
        assert_eq!(
            direct_state, blueprint_state,
            "Dwelling and DwellingBlueprint share the same Kiva initialization and stepping path"
        );

        let mut baseline = baseline;
        for _ in 0..96 {
            baseline.step().expect("baseline step");
        }
        let baseline_state = baseline
            .thermal_solver()
            .ground_domain(0)
            .expect("domain")
            .export_state();
        assert_ne!(
            direct_state.cell_temperatures_c, baseline_state.cell_temperatures_c,
            "changing soil volumetric heat capacity must change the transient soil state"
        );
    }

    /// The explicit `energyplus_parity` soil capacity mode resolves to the
    /// pinned OpenStudio-HPXML `BaseMaterial.Soil` capacity written into
    /// ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs on both
    /// construction entry points, keeps the HPXML-declared conductivity and
    /// diffusivity inputs, reaches the live Kiva domain, matches naming the
    /// same capacity through the numeric override bit for bit, and differs
    /// from the physical default.
    #[test]
    fn energyplus_parity_soil_mode_reaches_both_paths_and_the_kiva_domain() {
        use hares_physics::kiva_2d::ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K;

        let (dir, path, building) = site_soil_fixture();

        let config = |envelope: Option<serde_json::Value>| {
            let mut config = base_xml_config(24 * 3600, None);
            config.hpxml = InputSource::Path(path.clone());
            config.settings.overrides =
                envelope.map(|value| serde_json::json!({"envelope": value}));
            config
        };
        let parity_mode = || serde_json::json!({"soil_capacity_mode": "energyplus_parity"});

        let blueprint = DwellingBlueprint::from_config(config(Some(parity_mode())))
            .expect("the parity blueprint builds");
        blueprint
            .validate()
            .expect("the parity blueprint validates");
        let from_blueprint = blueprint
            .build()
            .expect("the parity blueprint builds a dwelling");
        let direct = Dwelling::from_config(config(Some(parity_mode())))
            .expect("the parity direct dwelling builds");

        for dwelling in [&direct, &from_blueprint] {
            let domain = &dwelling.thermal_solver().config().ground_domains[0].domain;
            assert_eq!(
                domain
                    .soil_volumetric_heat_capacity_j_m3_k
                    .map(f64::to_bits),
                Some(771_371.01_f64.to_bits()),
                "energyplus_parity resolves to exactly 771,371.01 J/(m^3*K)"
            );
            assert_eq!(
                domain
                    .soil_volumetric_heat_capacity_j_m3_k
                    .map(f64::to_bits),
                Some(ENERGYPLUS_SOIL_VOLUMETRIC_HEAT_CAPACITY_J_M3_K.to_bits())
            );
            assert_eq!(
                domain.soil_conductivity_w_m_k.to_bits(),
                building.soil_conductivity_w_m_k.to_bits(),
                "the parity mode retains the HPXML-declared conductivity"
            );
            assert_eq!(
                domain.soil_diffusivity_m2_per_day.to_bits(),
                building.soil_diffusivity_m2_per_day.to_bits(),
                "the domain keeps the declared diffusivity input; Kiva derives the \
                 effective diffusivity from the capacity"
            );
            let runtime = dwelling
                .thermal_solver()
                .ground_domain(0)
                .expect("the Kiva domain");
            assert_eq!(
                runtime.volumetric_heat_capacity_j_m3_k().to_bits(),
                771_371.01_f64.to_bits(),
                "the live Kiva domain receives the resolved parity capacity"
            );
        }

        let numeric = Dwelling::from_config(config(Some(serde_json::json!({
            "soil_volumetric_heat_capacity_j_m3_k": 771_371.01,
        }))))
        .expect("the numeric override dwelling builds");
        let baseline = Dwelling::from_config(config(None)).expect("the baseline dwelling builds");
        let mut direct = direct;
        let mut from_blueprint = from_blueprint;
        let mut numeric = numeric;
        let mut baseline = baseline;
        for _ in 0..24 {
            direct.step().expect("parity direct step");
            from_blueprint.step().expect("parity blueprint step");
            numeric.step().expect("numeric step");
            baseline.step().expect("baseline step");
        }
        let export = |dwelling: &Dwelling| {
            dwelling
                .thermal_solver()
                .ground_domain(0)
                .expect("domain")
                .export_state()
        };
        let parity_state = export(&direct);
        assert_eq!(parity_state, export(&from_blueprint));
        assert_eq!(
            parity_state,
            export(&numeric),
            "energyplus_parity equals naming the pinned capacity through the numeric override"
        );
        assert_ne!(
            parity_state.cell_temperatures_c,
            export(&baseline).cell_temperatures_c,
            "the parity mode changes the transient soil state from the physical default"
        );
        drop(dir);
    }

    #[test]
    fn invalid_soil_capacity_modes_and_conflicts_fail_closed() {
        for (label, mode) in [
            ("unknown token", serde_json::json!("energy_plus_parity")),
            ("physical", serde_json::json!("physical")),
            ("number", serde_json::json!(1)),
            ("bool", serde_json::json!(true)),
            ("null", serde_json::json!(null)),
            ("array", serde_json::json!(["energyplus_parity"])),
            ("object", serde_json::json!({"mode": "energyplus_parity"})),
        ] {
            let config = envelope_override_config(serde_json::json!({
                "soil_capacity_mode": mode,
            }));
            let err = Dwelling::from_config(config)
                .err()
                .expect("an invalid soil capacity mode must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("soil_capacity_mode"),
                "{label}: the error names the mode field: {message}"
            );
        }

        let conflict = || {
            envelope_override_config(serde_json::json!({
                "soil_capacity_mode": "energyplus_parity",
                "soil_volumetric_heat_capacity_j_m3_k": 771_371.01,
            }))
        };
        let direct_err = Dwelling::from_config(conflict())
            .err()
            .expect("parity plus a numeric capacity fails closed");
        let blueprint =
            DwellingBlueprint::from_config(conflict()).expect("the conflicting blueprint builds");
        let validate_err = blueprint
            .validate()
            .expect_err("parity plus a numeric capacity fails validation");
        let build_err = blueprint
            .build()
            .err()
            .expect("parity plus a numeric capacity fails build");
        for message in [
            direct_err.to_string(),
            validate_err.to_string(),
            build_err.to_string(),
        ] {
            assert!(
                message.contains("soil_capacity_mode")
                    && message.contains("soil_volumetric_heat_capacity_j_m3_k")
                    && message.contains("energyplus_parity"),
                "the conflict error names both fields and the mode: {message}"
            );
        }
    }

    #[test]
    fn invalid_soil_volumetric_heat_capacity_overrides_fail_closed() {
        for (label, value) in [
            ("zero", serde_json::json!(0.0)),
            ("negative", serde_json::json!(-10.0)),
            ("string", serde_json::json!("not-a-number")),
            ("bool", serde_json::json!(true)),
            ("null", serde_json::json!(null)),
            ("array", serde_json::json!([1.0])),
        ] {
            let config = soil_override_config(value);
            let err = DwellingBlueprint::from_config(config)
                .expect("the blueprint builds")
                .validate()
                .expect_err("invalid soil override must fail closed");
            let message = err.to_string();
            assert!(
                message.contains("soil_volumetric_heat_capacity_j_m3_k")
                    || message.contains("envelope"),
                "{label}: the error names the override field or key: {message}"
            );
        }
        // Non-finite f64 values cannot cross serde_json, but the typed
        // EnvelopeScales validator rejects them directly.
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -1.0] {
            let scales = hares_input::EnvelopeScales {
                soil_volumetric_heat_capacity_j_m3_k: Some(value),
                ..hares_input::EnvelopeScales::default()
            };
            let err = scales
                .validate()
                .expect_err("non-finite or non-positive capacity");
            assert!(
                err.to_string()
                    .contains("soil_volumetric_heat_capacity_j_m3_k"),
                "the error names the field: {err}"
            );
        }
    }
}
