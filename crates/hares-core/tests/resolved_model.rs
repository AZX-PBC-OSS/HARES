//! The resolved-parameter read-back's acceptance tests: the parameters the
//! physics actually uses, read back from the built dwelling, each with the
//! value the assembly resolved. Assembly-time parameters do not move while
//! stepping; live roster and DER operations refresh their own metadata.

use std::path::{Path, PathBuf};

use chrono::{Duration, TimeZone};
use hares_core::{
    Dwelling, DwellingBlueprint, DwellingConfig, DwellingSettings, RValueSource, SideRatioSource,
    WindowHeightSource,
};
use hares_equipment::der1547::GridCode;
use hares_equipment::{
    DerUpdate, Equipment, EquipmentConfig, EquipmentRegistry, GasFurnaceConfig, PvConfig,
};
use hares_input::hpxml::ZoneType;
use hares_input::{
    DefaultsSource, InputSource, RowSelection, SetpointSource, SimulationConfig,
    SiteLocationOverride, WeatherInput,
};
use hares_physics::solar::OverhangGeometry;
use hares_types::{EndUse, InverterPriority};
use serde_json::json;

mod common;
use common::multi_der_names;

#[path = "../../../tests/support/denver_offset.rs"]
mod denver_offset;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn canonical_weather() -> PathBuf {
    project_root().join("data/examples/USA_CO_Denver.epw")
}

fn fixture(name: &str) -> PathBuf {
    project_root()
        .join("tests/fixtures/hpxml/ochre_samples")
        .join(name)
}

/// The shared canonical weather and overhung parity fixture's schedule, over the same
/// settings the base fixture uses: the assembly-time read-back is independent
/// of the run, so only the HPXML's overhangs matter here.
fn cz4a_config() -> DwellingConfig {
    let home = project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh");
    let mut config = config(&home.join("building.xml"));
    config.schedule = Some(InputSource::Path(home.join("schedule.csv")));
    config.weather = WeatherInput::Path(canonical_weather());
    config
}

fn config(hpxml: &Path) -> DwellingConfig {
    let start_time = denver_offset::denver_offset()
        .with_ymd_and_hms(2023, 1, 15, 10, 0, 0)
        .single()
        .expect("valid start time");
    DwellingConfig {
        hpxml: InputSource::Path(hpxml.to_path_buf()),
        schedule: Some(InputSource::Path(
            project_root().join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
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
                start_time,
                duration: Duration::hours(2),
                time_res: Duration::seconds(900),
                reports: Vec::new(),
                diagnostics: false,
                metrics: false,
                output_chunk_size: 1024,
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
            },
            None,
            1,
            None,
        ),
        zone_manifest: None,
    }
}

/// The parameter named `name` on the named equipment, from the read-back.
fn parameter<'a>(
    model: &'a hares_core::ResolvedModel,
    equipment: &str,
    name: &str,
) -> &'a hares_types::ResolvedParameter {
    let eq = model
        .equipment
        .iter()
        .find(|eq| eq.name == equipment)
        .unwrap_or_else(|| panic!("the read-back carries '{equipment}'"));
    eq.parameters
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("'{equipment}' reports no '{name}' parameter"))
}

/// The read-back is available from build on, before the first step, and
/// the value a full run leaves is the value the build computed: the
/// assembly-time read-back is not rebuilt or mutated by stepping.
#[test]
fn resolved_model_available_before_simulating() {
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    let before = dwelling.resolved_model().clone();

    dwelling.simulate().expect("the run completes");

    assert_eq!(
        &before,
        dwelling.resolved_model(),
        "the resolved model read after a full run equals the build-time read-back"
    );
}

/// The warning snapshot is taken after assembly and before warm-up. A build
/// that emits both an assembly warning and a warm-up non-convergence warning
/// keeps only the former on the resolved model, while the dwelling's drain
/// still carries both.
#[test]
fn resolved_model_warnings_exclude_warmup_warnings() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = base.replacen("<UFactor>0.33</UFactor>", "<UFactor>1.4</UFactor>", 1);
    assert_ne!(base, edited, "the window U-factor anchor must match");
    let (_dir, hpxml_path) = write_hpxml(&edited);
    let mut config = config(&hpxml_path);
    config.settings.sim_config.warmup = hares_input::Warmup::Converge(hares_input::WarmupConfig {
        min_days: 1,
        max_days: 1,
        ..hares_input::WarmupConfig::default()
    });

    let mut dwelling = Dwelling::from_config(config).expect("the warning-producing build runs");
    let snapshot = dwelling.resolved_model().warnings.clone();
    assert!(
        snapshot
            .iter()
            .any(|warning| warning.message.contains("WindowUFactor")),
        "the assembly warning must make this comparison non-vacuous: {snapshot:?}"
    );
    assert!(
        snapshot
            .iter()
            .all(|warning| warning.source.as_ref() != "warmup"),
        "the pre-warm-up snapshot must not acquire warm-up warnings: {snapshot:?}"
    );

    let drained = dwelling.take_warnings();
    assert!(
        drained
            .iter()
            .any(|warning| warning.message.contains("WindowUFactor"))
            && drained.iter().any(|warning| {
                warning.source.as_ref() == "warmup"
                    && warning.message.contains("failed to converge")
            }),
        "the non-destructive snapshot leaves both warnings for the caller: {drained:?}"
    );
    assert_eq!(dwelling.resolved_model().warnings, snapshot);
}

/// Changing the HPXML's furnace efficiency changes only that furnace's
/// AFUE in the read-back, to the edited value: every other reported
/// parameter, every boundary, window and the infiltration are the same
/// values the unedited input resolves.
#[test]
fn resolved_model_reflects_hpxml_efficiency_edit() {
    let baseline = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    // The one AFUE Value element in the fixture (the emittance elements
    // carry bare numbers, not Value children).
    assert_eq!(
        baseline.matches("<Value>0.92</Value>").count(),
        1,
        "the edit anchor must match exactly the furnace's efficiency element"
    );
    let edited_xml = baseline.replacen("<Value>0.92</Value>", "<Value>0.80</Value>", 1);

    let dir = tempfile::tempdir().expect("temp dir");
    let edited_path = dir.path().join("edited.xml");
    std::fs::write(&edited_path, edited_xml).expect("the edited HPXML writes");

    let baseline_dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the baseline builds");
    let edited_dwelling =
        Dwelling::from_config(config(&edited_path)).expect("the edited dwelling builds");

    let before = baseline_dwelling.resolved_model().clone();
    let after = edited_dwelling.resolved_model().clone();

    assert_eq!(
        before.equipment.len(),
        after.equipment.len(),
        "the edit resolves the same equipment"
    );
    let mut changed: Vec<String> = Vec::new();
    for (b, a) in before.equipment.iter().zip(&after.equipment) {
        assert_eq!(b.name, a.name, "the same equipment order");
        assert_eq!(b.heating_setpoint, a.heating_setpoint);
        assert_eq!(b.cooling_setpoint, a.cooling_setpoint);
        for (pb, pa) in b.parameters.iter().zip(&a.parameters) {
            if pb.name == pa.name && pb.value == pa.value && pb.unit == pa.unit {
                continue;
            }
            let site = format!("{}.{}", b.name, pb.name);
            assert_eq!(
                pb.name, "afue",
                "only the furnace's AFUE may move; {site} moved too"
            );
            changed.push(site);
        }
    }
    assert_eq!(
        changed,
        vec!["Gas Furnace.afue".to_string()],
        "exactly the furnace's AFUE changes"
    );
    let afue = parameter(&after, "Gas Furnace", "afue");
    assert_eq!(afue.value, 0.80, "the AFUE reads back the edited value");
    assert_eq!(before.boundaries, after.boundaries, "boundaries unchanged");
    assert_eq!(before.windows, after.windows, "windows unchanged");
    // The infiltration's measurement is untouched by the edit; the flue
    // flag follows the OpenStudio-HPXML rule over the resolved systems
    // (defaults.rb:5096-5132), so the AFUE 0.80 furnace in conditioned
    // space is atmospheric where the 0.92 furnace was not.
    assert_eq!(before.infiltration.ach50, after.infiltration.ach50);
    assert_eq!(before.infiltration.ela_m2, after.infiltration.ela_m2);
    assert_eq!(
        before.infiltration.constant_ach,
        after.infiltration.constant_ach
    );
    assert_eq!(before.infiltration.height_m, after.infiltration.height_m);
    assert_eq!(before.infiltration.shielding, after.infiltration.shielding);
    assert_eq!(
        before.infiltration.has_flue,
        Some(false),
        "the unedited systems carry no flue: the AFUE 0.92 furnace clears the rule"
    );
    assert_eq!(
        after.infiltration.has_flue,
        Some(true),
        "the flue flag follows the rule over the edited systems: the AFUE 0.80 \
         furnace in conditioned space is atmospheric"
    );
}

/// A fixture without HeatingCapacity reports the autosized capacity the
/// equipment uses: the read-back's value is the resolved one, finite and
/// positive, not a zero placeholder.
#[test]
fn resolved_model_reports_autosized_capacity() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = dir.path().join("home.xml");
    std::fs::write(&hpxml_path, furnace_without_heating_capacity_hpxml())
        .expect("the fixture HPXML writes");

    let dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("the autosized dwelling builds");
    let capacity = parameter(dwelling.resolved_model(), "Gas Furnace", "rated_capacity_w");
    assert!(
        capacity.value.is_finite() && capacity.value > 0.0,
        "the autosized capacity the physics uses reads back finite and positive, got {}",
        capacity.value
    );
    assert_eq!(capacity.unit, hares_types::Unit::Watt);
}

/// Every opaque boundary's effective resistance equals the read-back's own
/// layer series plus films to 1e-12 relative, including the Kiva-coupled
/// slab and below-grade foundation wall's real construction stacks. An
/// outside-facing boundary's series is every layer's resistance; a same-zone
/// fin's is the EnergyPlus adiabatic zero-flux cut's kept-layer series (the
/// cut layer scaled by its kept fraction), which the read-back reports. The
/// diagnostic's total is that same series plus the films, so
/// `sum(layers) + films == r_effective` holds uniformly.
#[test]
fn resolved_layers_sum_to_the_boundary_resistance() {
    let dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    let model = dwelling.resolved_model();
    assert!(
        !model.boundaries.is_empty(),
        "the read-back carries the assembled boundaries"
    );
    let mut checked = 0;
    for boundary in &model.boundaries {
        if matches!(
            boundary.kind,
            hares_input::hpxml::BoundaryType::Window | hares_input::hpxml::BoundaryType::Skylight
        ) {
            continue;
        }
        let layers: f64 = boundary.layers.iter().map(|l| l.r_m2k_w).sum();
        let expected = layers + boundary.films_m2k_w;
        let relative = ((expected - boundary.r_effective_m2k_w) / boundary.r_effective_m2k_w).abs();
        assert!(
            relative <= 1e-12,
            "boundary '{}': the read-back's layer series plus films must equal \
             the effective resistance {} to 1e-12 relative, got {relative}",
            boundary.id,
            boundary.r_effective_m2k_w
        );
        checked += 1;
    }
    assert!(
        checked >= 4,
        "base.xml's outside-facing opaque boundaries must be checked, checked {checked}"
    );
}

/// The same-zone fins' effective resistance pinned to the physical fin
/// series plus the interior film: the EnergyPlus adiabatic zero-flux cut's
/// kept-layer series, from the cut plane to the inside face. The furniture
/// mass's single LUT layer keeps its interior half, the partition wall's
/// symmetric stack keeps the middle layer's half plus the interior layer,
/// and the one interior film rides the zone-facing edge. These are the
/// values the read-back reports and the RC assembly's diagnostic total.
#[test]
fn same_zone_fin_r_pins_the_physical_series() {
    let dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    let model = dwelling.resolved_model();
    let fin = |id: &str| {
        let boundary = model
            .boundaries
            .iter()
            .find(|b| b.id == id)
            .unwrap_or_else(|| panic!("'{id}' is in the read-back"));
        assert!(boundary.same_zone, "'{id}' is a same-zone fin");
        boundary
    };
    let furniture = fin("conditioned_furniture");
    assert!(
        (furniture.r_effective_m2k_w - 0.985_097_529_258_777_6).abs()
            < 1e-12 * furniture.r_effective_m2k_w,
        "the furniture mass's effective R is the physical fin series, got {}",
        furniture.r_effective_m2k_w
    );
    let wall = fin("interior_wall");
    assert!(
        (wall.r_effective_m2k_w - 0.517_777_529_258_777_6).abs() < 1e-12 * wall.r_effective_m2k_w,
        "the interior partition wall's effective R is the physical fin series, got {}",
        wall.r_effective_m2k_w
    );
}

/// The parity furnace fixture's dwelling, loaded the way the core output
/// regressions load their parity fixtures: the fixture's own sim config,
/// the reports dropped (these tests read in-memory state).
fn parity_furnace_dwelling() -> Dwelling {
    let root = project_root()
        .join("tests/fixtures/parity")
        .join("cz2a_gas_furnace_ac_res_wh");
    let config_value: toml::Value = toml::from_str(
        &std::fs::read_to_string(root.join("config.toml")).expect("the fixture config.toml reads"),
    )
    .expect("the fixture config.toml parses");
    let sim_table = config_value
        .get("simulation")
        .and_then(|value| value.as_table())
        .expect("the fixture config.toml has [simulation]");
    let mut sim_config =
        SimulationConfig::from_toml(&toml::to_string(sim_table).expect("the table serializes"))
            .expect("the fixture sim config parses");
    sim_config.reports = Vec::new();
    Dwelling::from_config(DwellingConfig {
        hpxml: InputSource::Path(root.join("building.xml")),
        schedule: Some(InputSource::Path(root.join("schedule.csv"))),
        weather: WeatherInput::Path(canonical_weather()),
        defaults: DefaultsSource::directory(project_root().join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config, None, 1, None),
        zone_manifest: None,
    })
    .expect("the fixture dwelling builds")
}

/// The read-back's values are the ones the steps use. At the run's first
/// full-fire step (pinned at step 0: the unified 60 s load-to-setpoint
/// control brings the cold-start zone to its heating setpoint at the first
/// step, so the furnace fires at full duty immediately) the furnace's step
/// telemetry fuel_input_w is the read-back's rated capacity over its
/// AFUE, bit for bit: the burner burns exactly the resolved values'
/// ratio.
#[test]
fn step_telemetry_uses_the_read_back_furnace_values() {
    use hares_types::telemetry_keys::{DUTY_CYCLE, FUEL_INPUT_W};

    let mut dwelling = parity_furnace_dwelling();
    let model = dwelling.resolved_model();
    let capacity = parameter(model, "Gas Furnace", "rated_capacity_w").value;
    let afue = parameter(model, "Gas Furnace", "afue").value;
    let full_fire_fuel_w = capacity / afue;

    let fuel_duty_at = |dwelling: &Dwelling| {
        let eq = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == "Gas Furnace")
            .expect("the fixture carries the gas furnace");
        let telemetry = eq.telemetry();
        (
            telemetry.get(FUEL_INPUT_W).unwrap_or_default(),
            telemetry.get(DUTY_CYCLE).unwrap_or_default(),
        )
    };
    let mut pinned_step = None;
    for step in 0..48 {
        dwelling.step().expect("the fixture steps");
        let (fuel, duty) = fuel_duty_at(&dwelling);
        if fuel > 0.0 && duty == 1.0 {
            pinned_step = Some((step, fuel));
            break;
        }
    }
    let (step, fuel) =
        pinned_step.expect("the furnace reaches full fire within the pinned horizon");
    assert_eq!(step, 0, "the first full-fire step is pinned");
    assert_eq!(
        fuel.to_bits(),
        full_fire_fuel_w.to_bits(),
        "the step's fuel input is the read-back's capacity over AFUE, bit for bit"
    );
}

/// The network's conductance is the reported R's reciprocal for one
/// envelope case: the diagnostic's per-boundary UA (area over the total
/// the network was built from) equals area over the read-back's
/// effective R, bit for bit, for the fixture's first outside-facing
/// precomputed boundary.
#[test]
#[cfg(debug_assertions)]
fn network_conductance_matches_the_reported_r() {
    use hares_envelope::boundary_rc::RCPath;

    let dwelling = parity_furnace_dwelling();
    let model = dwelling.resolved_model();
    let diagnostics = dwelling.envelope_diagnostics();
    assert_eq!(
        model.boundaries.len(),
        diagnostics.boundaries.len(),
        "the read-back and the diagnostics list the same boundaries in the same order"
    );
    let case = model
        .boundaries
        .iter()
        .zip(&diagnostics.boundaries)
        .find(|(b, d)| d.path == RCPath::Precomputed && !b.same_zone)
        .expect("the fixture carries an outside-facing precomputed boundary");
    let (boundary, diagnostic) = case;
    let from_read_back = boundary.area_m2 / boundary.r_effective_m2k_w;
    assert_eq!(
        diagnostic.ua_w_per_k.to_bits(),
        from_read_back.to_bits(),
        "boundary '{}': the network's conductance is the reported R's reciprocal",
        boundary.id
    );
}

/// A cited default's parameter reads back as the default with the
/// default's value; an input's as the input with the input's value:
/// base.xml's declared furnace efficiency and capacity read back at the
/// input's values with the HPXML setpoints the input declares, while a
/// furnace the input gives no setpoints for reads back the
/// manual-thermostat default profile the rule cites.
#[test]
fn resolved_parameters_read_back_the_input_value_and_the_cited_default() {
    let dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    let model = dwelling.resolved_model();

    // The input's values, read back as the input's: the AFUE the element
    // declares, and the HeatingCapacity converted from its Btu/h input
    // unit to the SI watts the physics uses (the same conversion the
    // resolver applies at the parse).
    assert_eq!(parameter(model, "Gas Furnace", "afue").value, 0.92);
    let capacity = parameter(model, "Gas Furnace", "rated_capacity_w");
    assert!(
        (capacity.value - hares_physics::units::power_btu_h_to_w(36_000.0)).abs()
            < 1e-9 * capacity.value,
        "the declared capacity reads back in SI watts, got {}",
        capacity.value
    );
    let furnace = model
        .equipment
        .iter()
        .find(|eq| eq.name == "Gas Furnace")
        .expect("the furnace is in the read-back");
    match &furnace.heating_setpoint {
        Some(SetpointSource::Hpxml {
            weekday_c,
            weekend_c,
        }) => {
            assert_eq!(weekday_c.len(), 24, "24 hourly weekday values");
            assert_eq!(weekend_c.len(), 24, "24 hourly weekend values");
            assert!(
                weekday_c.iter().all(|v| (*v - 20.0).abs() < 1e-9),
                "the HPXML's 68 F heating setpoint reads back in Celsius: {weekday_c:?}"
            );
        }
        other => panic!("the declared HPXML setpoints read back as input, got {other:?}"),
    }

    // The cited default, read back as the default: the minimal furnace
    // fixture declares no HVACControl and its schedule carries no setpoint
    // column, so the OS-HPXML manual-thermostat default is what applies.
    let dir = tempfile::tempdir().expect("temp dir");
    let hpxml_path = dir.path().join("home.xml");
    std::fs::write(&hpxml_path, furnace_without_heating_capacity_hpxml())
        .expect("the fixture HPXML writes");
    let dwelling = Dwelling::from_config(config(&hpxml_path)).expect("the minimal dwelling builds");
    let furnace = dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|eq| eq.name == "Gas Furnace")
        .expect("the minimal dwelling's furnace is in the read-back");
    assert_eq!(
        furnace.heating_setpoint,
        Some(SetpointSource::DefaultProfile {
            profile: SetpointSource::MANUAL_THERMOSTAT.to_string(),
        }),
        "the cited default reads back as the default profile"
    );
}

// ===========================================================================
// The HPXML domain changes observed through the real Dwelling construction
// ===========================================================================

/// Write `xml` to a fresh temporary `home.xml` and return the file with
/// the directory that owns it: the caller keeps the directory alive for
/// the build, which reads the file once at construction.
fn write_hpxml(xml: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("home.xml");
    std::fs::write(&path, xml).expect("the HPXML writes");
    (dir, path)
}

/// `xml` with its first `<element>...</element>` block removed, the tags
/// matched by name (no fixture carries a nested block of the same name).
fn without_element(xml: &str, element: &str) -> String {
    let open = format!("<{element}>");
    let close = format!("</{element}>");
    let start = xml.find(&open).expect("the element opens");
    let end = xml[start..].find(&close).expect("the element closes") + start + close.len();
    format!("{}{}", &xml[..start], &xml[end..])
}

/// A home's declared SI capacity reaches the built furnace unchanged:
/// `HeatingCapacity units="W"` routes through the units-aware power read
/// to the resolved `rated_capacity_w` the physics uses, not the Btu/h
/// default conversion the unit-blind read applied.
#[test]
fn unit_tagged_heating_capacity_reaches_the_built_furnace() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = base.replacen(
        "<HeatingCapacity>36000.0</HeatingCapacity>",
        "<HeatingCapacity units=\"W\">18000</HeatingCapacity>",
        1,
    );
    assert_ne!(base, edited, "the furnace capacity anchor must match");

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let dwelling = Dwelling::from_config(config(&hpxml_path)).expect("the edited dwelling builds");
    let capacity = parameter(dwelling.resolved_model(), "Gas Furnace", "rated_capacity_w");
    assert_eq!(
        capacity.value, 18_000.0,
        "units=\"W\" must reach the built furnace unchanged, not be re-scaled as Btu/h"
    );
}

/// The standard cooling efficiency reaches the built air conditioner's EIR
/// even when a legacy direct child sits beside it: the shared reader reads
/// the legacy `SEER` only as a fallback, so the built dwelling's cooling EIR
/// equals the baseline's and the legacy value never wins.
#[test]
fn standard_cooling_efficiency_wins_over_legacy_child_in_the_built_dwelling() {
    let baseline_dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the baseline builds");
    let baseline_eir = parameter(
        baseline_dwelling.resolved_model(),
        "Air Conditioner",
        "rated_eir",
    )
    .value;

    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = base.replacen(
        "<SensibleHeatFraction>0.73</SensibleHeatFraction>",
        "<SEER>25.0</SEER>\n              <SensibleHeatFraction>0.73</SensibleHeatFraction>",
        1,
    );
    assert_ne!(base, edited, "the cooling-system anchor must match");

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let edited_dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("the edited dwelling builds");
    let edited_eir = parameter(
        edited_dwelling.resolved_model(),
        "Air Conditioner",
        "rated_eir",
    )
    .value;
    assert_eq!(
        edited_eir, baseline_eir,
        "the standard AnnualCoolingEfficiency must win over the legacy direct <SEER>"
    );
}

/// A room AC's CEER rating reaches the built cooler's EIR through the real
/// resolver, and the conversion warning travels with the equipment warnings
/// rather than being dropped after resolution.
#[test]
fn room_ac_ceer_reaches_the_built_cooler_and_warning_log() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let room_ac = base.replacen(
        "<CoolingSystemType>central air conditioner</CoolingSystemType>",
        "<CoolingSystemType>room air conditioner</CoolingSystemType>",
        1,
    );
    assert_ne!(base, room_ac, "the cooling-system type anchor must match");
    let edited = room_ac.replacen(
        "<Units>SEER</Units>\n                <Value>13.0</Value>",
        "<Units>CEER</Units>\n                <Value>11.0</Value>",
        1,
    );
    assert_ne!(room_ac, edited, "the cooling efficiency anchor must match");

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let mut dwelling = Dwelling::from_config(config(&hpxml_path)).expect("the room AC builds");
    let rated_eir = parameter(dwelling.resolved_model(), "Room AC", "rated_eir").value;
    let expected_eir = hares_physics::constants::BTU_PER_HR_PER_W / (11.0 * 1.01);
    assert!(
        (rated_eir - expected_eir).abs() < 1e-12,
        "CEER 11 must reach the built Room AC as EIR {expected_eir}, got {rated_eir}"
    );
    let warnings = dwelling.take_warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.source.as_ref() == "hpxml" && warning.message.contains("CEER")),
        "the resolver's CEER conversion warning must reach the dwelling log, got {warnings:?}"
    );
}

/// A home with no space conditioning still builds, and its unit-tagged
/// water-heater capacity reaches the built water heater: scoping a water
/// heater out of the space-conditioning capacity must not drop the water
/// heater's own `HeatingCapacity` from its resolution.
#[test]
fn water_heater_only_unit_tagged_capacity_reaches_the_built_water_heater() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let without_hvac = without_element(&base, "HVAC");
    let edited = without_hvac.replacen(
        "<HeatingCapacity>18767.0</HeatingCapacity>",
        "<HeatingCapacity units=\"W\">18000</HeatingCapacity>",
        1,
    );
    assert_ne!(
        without_hvac, edited,
        "the water-heater capacity anchor must match"
    );

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("a water-heater-only home builds");
    let capacity = parameter(
        dwelling.resolved_model(),
        "Electric Resistance Water Heater",
        "heating_capacity_w",
    );
    assert_eq!(
        capacity.value, 18_000.0,
        "units=\"W\" on the water heater's HeatingCapacity must reach the built heater"
    );
}

/// A storage water heater's HPXML jacket reaches the built tank as the
/// OpenStudio-HPXML side-wall conductance: the shipped high-EF ResStock tank
/// is capped by the HARES positivity bound, a genuinely uncapped tank matches
/// the raw side-wall subtraction, and a negative JacketRValue fails the build
/// closed with a typed error naming the field and rejected value.
#[test]
fn storage_water_heater_jacket_reaches_the_built_tank() {
    // Capped high-EF case: bldg0000007 (30 gal electric, EF 0.97, R-6.2).
    let high_ef = Dwelling::from_config(resstock_config("bldg0000007", "G1500030"))
        .expect("the high-EF ResStock dwelling builds");
    let high_ef_ua = parameter(
        high_ef.resolved_model(),
        "Electric Resistance Water Heater",
        "ua_w_k",
    )
    .value;
    // The OpenStudio-HPXML reference model evaluated with the codebase's
    // r_value_ip_to_si conversion (uom) yields this value; a hand-derived
    // imperial factor rounds it to 0.325611133.
    assert!(
        (high_ef_ua - 0.325_611_144_613_209_3).abs() < 1e-9,
        "the capped high-EF tank UA moved: got {high_ef_ua}"
    );

    // Uncapped case: base.xml with EF 0.90 and a R-10 jacket. Resolve the
    // pre-jacket UA from the same home without the jacket, then compare the
    // jacketed UA against the raw OpenStudio-HPXML side-wall subtraction.
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let no_jacket = base.replacen(
        "<EnergyFactor>0.95</EnergyFactor>",
        "<EnergyFactor>0.90</EnergyFactor>",
        1,
    );
    assert_ne!(
        base, no_jacket,
        "the base water-heater EF anchor must match"
    );
    let with_jacket = no_jacket.replacen(
        "<EnergyFactor>0.90</EnergyFactor>",
        "<EnergyFactor>0.90</EnergyFactor>\n            <WaterHeaterInsulation>\n              <Jacket>\n                <JacketRValue>10.0</JacketRValue>\n              </Jacket>\n            </WaterHeaterInsulation>",
        1,
    );
    assert_ne!(
        no_jacket, with_jacket,
        "the base water-heater jacket anchor must match"
    );

    let (_no_dir, no_path) = write_hpxml(&no_jacket);
    let (_jacket_dir, jacket_path) = write_hpxml(&with_jacket);
    let unjacketed = Dwelling::from_config(config(&no_path)).expect("the unjacketed home builds");
    let ua_base = parameter(
        unjacketed.resolved_model(),
        "Electric Resistance Water Heater",
        "ua_w_k",
    )
    .value;
    let volume_m3 = parameter(
        unjacketed.resolved_model(),
        "Electric Resistance Water Heater",
        "tank_volume_m3",
    )
    .value;
    let jacketed = Dwelling::from_config(config(&jacket_path)).expect("the jacketed home builds");
    let ua_adj = parameter(
        jacketed.resolved_model(),
        "Electric Resistance Water Heater",
        "ua_w_k",
    )
    .value;

    // HPXML omits TankHeight, so the model uses its documented 1.2 m default.
    let height_m = 1.2;
    let diameter_m = (4.0 * volume_m3 / (std::f64::consts::PI * height_m)).sqrt();
    let jacket_r_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0);
    let r_pre_m2_k_w = hares_physics::units::r_value_ip_to_si(10.0 + 1.0 / 1.3 + 1.0 / 52.8);
    let side_area_m2 = std::f64::consts::PI * diameter_m * height_m;
    let oracle = ua_base
        - (jacket_r_m2_k_w / (r_pre_m2_k_w + jacket_r_m2_k_w)) * (side_area_m2 / r_pre_m2_k_w);
    assert!(
        (ua_adj - oracle).abs() <= 1e-12,
        "the uncapped tank must match the OpenStudio-HPXML side-wall oracle {oracle}, \
         got {ua_adj}"
    );
    assert!(
        ua_adj < ua_base,
        "the jacket must lower the uncapped tank UA: {ua_adj} < {ua_base}"
    );

    // Fail-closed case: a negative JacketRValue fails the build with a typed
    // error naming the field and its rejected SI value.
    let negative = no_jacket.replacen(
        "<EnergyFactor>0.90</EnergyFactor>",
        "<EnergyFactor>0.90</EnergyFactor>\n            <WaterHeaterInsulation>\n              <Jacket>\n                <JacketRValue>-5.0</JacketRValue>\n              </Jacket>\n            </WaterHeaterInsulation>",
        1,
    );
    let (_bad_dir, bad_path) = write_hpxml(&negative);
    let err = match Dwelling::from_config(config(&bad_path)) {
        Err(err) => err,
        Ok(_) => panic!("a negative JacketRValue must fail the build closed"),
    };
    assert!(
        matches!(err, hares_types::HaresError::Equipment(_)),
        "the build error must be a typed equipment validation error, got: {err:?}"
    );
    let message = err.to_string();
    let rejected_si_value = hares_physics::units::r_value_ip_to_si(-5.0);
    assert!(
        message.contains("jacket_r_value_m2_k_w")
            && message.contains(&rejected_si_value.to_string()),
        "the build error must name jacket_r_value_m2_k_w and its rejected SI value \
         {rejected_si_value}, got: {message}"
    );
}

/// A window above the EnergyPlus Step 1 ceiling is refused at the parse
/// boundary with the window diagnostic, before the decomposition's
/// physics backstop the corrupted-TOML construction exercises: the domain
/// check and the decomposition share one ceiling.
#[test]
fn window_above_the_step1_ceiling_fails_construction_with_the_window_diagnostic() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    // 1.8 Btu/(h*ft2*F) ~ 10.2 W/(m2*K), above the 9.6616 ceiling.
    let edited = base.replacen("<UFactor>0.33</UFactor>", "<UFactor>1.8</UFactor>", 1);
    assert_ne!(base, edited, "the window U-factor anchor must match");

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let err = match Dwelling::from_config(config(&hpxml_path)) {
        Err(err) => err,
        Ok(_) => panic!("a window above the ceiling must fail construction"),
    };
    let msg = err.to_string();
    assert!(
        msg.contains("WindowUFactor"),
        "the construction error must name the window U-factor domain check, got: {msg}"
    );
}

/// A window above the flat-glazing guideline but below the ceiling builds,
/// and its domain warning reaches the built dwelling's warning log: the
/// validation warning survives the parse-to-run wiring instead of being
/// dropped between the two.
#[test]
fn window_above_the_guideline_builds_and_forwards_the_warning() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    // 1.4 Btu/(h*ft2*F) ~ 7.95 W/(m2*K), above the 7.0 guideline and below
    // the 9.6616 ceiling.
    let edited = base.replacen("<UFactor>0.33</UFactor>", "<UFactor>1.4</UFactor>", 1);
    assert_ne!(base, edited, "the window U-factor anchor must match");

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let mut dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("a guideline-band window builds");
    let warnings = dwelling.take_warnings();
    assert!(
        warnings.iter().any(|w| w.message.contains("WindowUFactor")),
        "the window U-factor warning must reach the built dwelling's log, got {warnings:?}"
    );
}

/// The exact Step 1 ceiling remains valid through public parsing and dwelling
/// construction, where its zero glass resistance reaches the RC and solar
/// paths. The next binary64 value is already covered as a rejection.
#[test]
fn window_at_the_step1_ceiling_builds_and_forwards_the_guideline_warning() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = base.replacen(
        "<UFactor>0.33</UFactor>",
        "<UFactor units=\"w/m2-k\">9.661626816420373</UFactor>",
        1,
    );
    assert_ne!(base, edited, "the window U-factor anchor must match");

    let (_dir, hpxml_path) = write_hpxml(&edited);
    let mut dwelling = Dwelling::from_config(config(&hpxml_path))
        .expect("the exact Step 1 ceiling is representable and must build");
    assert!(
        dwelling
            .take_warnings()
            .iter()
            .any(|warning| warning.message.contains("WindowUFactor")),
        "the exact ceiling is above the flat-glazing guideline and must warn"
    );
}

/// The minimal furnace fixture, verbatim from `autosize_from_config.rs`'s
/// builder so the read-back and the autosize row describe one input: no
/// HeatingCapacity, no HVACControl, one wall, one roof, one window.
fn furnace_without_heating_capacity_hpxml() -> &'static str {
    r#"<HPXML xmlns="http://hpxmlonline.com/2019/10" schemaVersion="4.0">
  <Building>
    <BuildingDetails>
      <BuildingSummary>
        <Site>
          <SiteType>suburban</SiteType>
          <ShieldingofHome>normal</ShieldingofHome>
          <Latitude>39.74</Latitude>
          <Longitude>-104.99</Longitude>
        </Site>
        <BuildingConstruction>
          <NumberofBedrooms>3</NumberofBedrooms>
          <ConditionedFloorArea units="ft2">2000</ConditionedFloorArea>
          <ConditionedBuildingVolume units="ft3">16000</ConditionedBuildingVolume>
          <NumberofConditionedFloorsAboveGrade>1</NumberofConditionedFloorsAboveGrade>
        </BuildingConstruction>
      </BuildingSummary>
      <Enclosure>
        <AirInfiltrationMeasurement>
          <BuildingAirLeakage>
            <UnitofMeasure>ACH</UnitofMeasure>
            <AirLeakage>0</AirLeakage>
          </BuildingAirLeakage>
        </AirInfiltrationMeasurement>
        <Walls>
          <Wall>
            <SystemIdentifier id="Wall1"/>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">1200.0</Area>
            <Azimuth>180</Azimuth>
            <WallType><WoodStud/></WallType>
            <Insulation>
              <AssemblyEffectiveRValue>13.0</AssemblyEffectiveRValue>
            </Insulation>
          </Wall>
        </Walls>
        <Roofs>
          <Roof>
            <SystemIdentifier id="Roof1"/>
            <InteriorAdjacentTo>living space</InteriorAdjacentTo>
            <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>
            <Area units="ft2">2000.0</Area>
            <RoofType>asphalt or fiberglass shingles</RoofType>
            <Pitch>4</Pitch>
            <Insulation>
              <AssemblyEffectiveRValue>30.0</AssemblyEffectiveRValue>
            </Insulation>
          </Roof>
        </Roofs>
        <Windows>
          <Window>
            <SystemIdentifier id="Win1"/>
            <Area units="ft2">40.0</Area>
            <Azimuth>180</Azimuth>
            <UFactor units="Btu/(h-ft2-F)">0.30</UFactor>
            <SHGC>0.40</SHGC>
            <InteriorShading>
              <SummerShadingCoefficient>0.70</SummerShadingCoefficient>
              <WinterShadingCoefficient>0.85</WinterShadingCoefficient>
            </InteriorShading>
            <AttachedToWall idref="Wall1"/>
          </Window>
        </Windows>
      </Enclosure>
      <Systems>
        <HVAC>
          <HeatingSystem>
            <HeatingSystemType><Furnace/></HeatingSystemType>
            <HeatingSystemFuel>natural gas</HeatingSystemFuel>
            <AnnualHeatingEfficiency>
              <Units>AFUE</Units>
              <Value>0.80</Value>
            </AnnualHeatingEfficiency>
          </HeatingSystem>
        </HVAC>
      </Systems>
    </BuildingDetails>
  </Building>
</HPXML>"#
}

// ===========================================================================
// Multifamily party-surface capacitance through the real assembly
// ===========================================================================

/// One boundary's capacitances through the real conversion and RC assembly:
/// the full LUT stack per area, and the capacitance the same-zone cut
/// actually leaves wired into the network, both in kJ/(m2*K).
struct BoundaryCapacitance {
    id: String,
    area_m2: f64,
    full_kj_m2k: f64,
    wired_kj_m2k: f64,
}

impl BoundaryCapacitance {
    fn wired_kj_k(&self) -> f64 {
        self.wired_kj_m2k * self.area_m2
    }
}

/// Assemble `xml`'s RC network with a given `DefaultsStore` the way the
/// dwelling does: the real `building_to_boundary_inputs` conversion and
/// `assemble_building_rc`.
/// The full-stack capacitance is the diagnostic's record (every LUT layer);
/// the wired capacitance is the sum of the boundary's own node
/// capacitances, the mass the same-zone cut leaves in the network.
fn assembled_boundary_capacitances_with_defaults(
    xml: &str,
    defaults: &hares_input::DefaultsStore,
) -> Vec<BoundaryCapacitance> {
    use hares_core::dwelling::{building_to_boundary_inputs, building_to_zone_inputs};
    use hares_envelope::boundary_rc::{
        InteriorLwrMethod, assemble_building_rc, derive_zone_capacitances,
    };

    let building = hares_input::hpxml::building::parse_building(xml).expect("the fixture parses");
    let n_zones = building.zones.len();
    let zone_inputs = building_to_zone_inputs(&building, n_zones);
    let boundary_inputs =
        building_to_boundary_inputs(&building, n_zones, defaults, 2.0, 10.0, 10.0)
            .expect("the boundary inputs resolve");
    let zone_caps = derive_zone_capacitances(
        &zone_inputs,
        hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
    )
    .expect("the zone capacitances derive");
    let (rc, diagnostics) = assemble_building_rc(
        &boundary_inputs,
        n_zones,
        &zone_caps,
        InteriorLwrMethod::StarMesh,
    )
    .expect("the RC network assembles");

    let full_by_idx: std::collections::HashMap<usize, f64> = diagnostics
        .boundaries
        .iter()
        .map(|d| (d.boundary_idx, d.capacitance_j_k))
        .collect();

    building
        .boundaries
        .iter()
        .enumerate()
        .map(|(idx, bd)| {
            let full_j_k = full_by_idx.get(&idx).copied().unwrap_or(0.0);
            let wired_j_k = rc
                .layer_info
                .get(&idx)
                .map(|info| {
                    let lo = info.inner_node.0.min(info.outer_node.0);
                    let hi = info.inner_node.0.max(info.outer_node.0);
                    rc.node_capacitances
                        .iter()
                        .filter(|(node, _)| node.0 >= lo && node.0 <= hi)
                        .map(|(_, cap)| cap)
                        .sum::<f64>()
                })
                .unwrap_or(0.0);
            BoundaryCapacitance {
                id: bd.id.clone(),
                area_m2: bd.area_m2,
                full_kj_m2k: full_j_k / bd.area_m2 / 1000.0,
                wired_kj_m2k: wired_j_k / bd.area_m2 / 1000.0,
            }
        })
        .collect()
}

fn assembled_boundary_capacitances(xml: &str) -> Vec<BoundaryCapacitance> {
    let defaults = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");
    assembled_boundary_capacitances_with_defaults(xml, &defaults)
}

fn capacitance_of<'a>(caps: &'a [BoundaryCapacitance], id: &str) -> &'a BoundaryCapacitance {
    caps.iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("'{id}' is in the assembled network"))
}

/// The multifamily fixture's party surfaces take the adjacent construction:
/// the full stack is the Adjacent row's, and the wired network keeps the
/// EnergyPlus adiabatic zero-flux cut's kept layers.
#[test]
fn multifamily_party_surface_assembly_capacitance() {
    let xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the fixture reads");
    let caps = assembled_boundary_capacitances(&xml);

    let wall = capacitance_of(&caps, "Wall2");
    assert!(
        (wall.full_kj_m2k - 39.156_757_993).abs() < 1e-6,
        "Wall2's full stack must be the Adjacent Wall/WoodStud row, got {}",
        wall.full_kj_m2k
    );
    let floor = capacitance_of(&caps, "Floor1");
    assert!(
        (floor.full_kj_m2k - 5.686_386_471).abs() < 1e-6,
        "Floor1's full stack must be the Adjacent Floor row, got {}",
        floor.full_kj_m2k
    );
    let ceiling = capacitance_of(&caps, "Floor2");
    assert!(
        (ceiling.full_kj_m2k - 3.706_094_118).abs() < 1e-6,
        "Floor2's full stack must be the Adjacent Ceiling row, got {}",
        ceiling.full_kj_m2k
    );

    let wired = |id: &str| capacitance_of(&caps, id).wired_kj_m2k;
    assert!(
        (wired("Wall2") - 20.847).abs() < 1e-3,
        "Wall2's wired mass must be the cut's kept layers, got {}",
        wired("Wall2")
    );
    assert!(
        (wired("Floor1") - 3.219).abs() < 1e-3,
        "Floor1's wired mass must be the cut's kept layers, got {}",
        wired("Floor1")
    );
    assert!(
        (wired("Floor2") - 2.399).abs() < 1e-3,
        "Floor2's wired mass must be the cut's kept layers, got {}",
        wired("Floor2")
    );

    let wired_total: f64 = ["Wall2", "Floor1", "Floor2"]
        .iter()
        .map(|id| capacitance_of(&caps, id).wired_kj_k())
        .sum();
    assert!(
        (wired_total - 1038.94).abs() < 0.01,
        "the party surfaces' wired RC capacitance must be 1038.94 kJ/K, got {wired_total}"
    );

    // The real Dwelling's read-back reports the same full stacks the raw
    // assembly does, so the party constructions reach the built dwelling.
    let dwelling = Dwelling::from_config(config(&fixture("base-bldgtype-multifamily.xml")))
        .expect("the multifamily dwelling builds");
    let model = dwelling.resolved_model();
    let full_kj_m2k = |id: &str| {
        let boundary = model
            .boundaries
            .iter()
            .find(|b| b.id == id)
            .unwrap_or_else(|| panic!("'{id}' is in the read-back"));
        boundary.c_j_k / boundary.area_m2 / 1000.0
    };
    assert!((full_kj_m2k("Wall2") - 39.156_757_993).abs() < 1e-6);
    assert!((full_kj_m2k("Floor1") - 5.686_386_471).abs() < 1e-6);
    assert!((full_kj_m2k("Floor2") - 3.706_094_118).abs() < 1e-6);
}

/// The CMU multifamily fixture's party walls take the adjacent construction
/// through the real assembly: the wired mass is the EnergyPlus adiabatic
/// zero-flux cut's kept layers, the party floor keeps its cut layers, the
/// party door attached to Wall3 is skipped (EnergyPlus prohibits subsurfaces
/// on adiabatic surfaces), so Door1 is absent from the assembled network and
/// Wall3 keeps its full gross area.
#[test]
fn resstock_cmu_party_surface_assembly_capacitance() {
    let path = project_root().join("tests/fixtures/resstock/2025.1/bldg0162486/home.xml");
    let xml = std::fs::read_to_string(path).expect("the fixture reads");
    let caps = assembled_boundary_capacitances(&xml);

    for id in ["Wall2", "Wall3", "Wall4"] {
        let wall = capacitance_of(&caps, id);
        assert!(
            (wall.full_kj_m2k - 243.764_588_2).abs() < 1e-4,
            "{id}'s full CMU stack must be the Adjacent Wall/ConcreteMasonryUnit row, got {}",
            wall.full_kj_m2k
        );
        assert!(
            (wall.wired_kj_m2k - 182.213).abs() < 1e-3,
            "{id}'s wired CMU mass must be the cut's kept layers, got {}",
            wall.wired_kj_m2k
        );
    }

    let wall3 = capacitance_of(&caps, "Wall3");
    assert!(
        (wall3.area_m2 - hares_physics::units::area_ft2_to_m2(201.2)).abs() < 1e-6,
        "Wall3 must keep its full gross area (201.2 ft2) with the party door \
         skipped, got {} m2",
        wall3.area_m2
    );
    assert!(
        !caps.iter().any(|c| c.id == "Door1"),
        "the party door attached to Wall3 must be absent from the assembled network"
    );

    let floor = capacitance_of(&caps, "Floor1");
    assert!(
        (floor.full_kj_m2k - 5.686_386_471).abs() < 1e-6,
        "Floor1's full stack must be the Adjacent Floor row, got {}",
        floor.full_kj_m2k
    );
    assert!(
        (floor.wired_kj_m2k - 3.219).abs() < 1e-3,
        "Floor1's wired mass must be the cut's kept layers, got {}",
        floor.wired_kj_m2k
    );
}

// ===========================================================================
// PartitionWallMass through the real assembly
// ===========================================================================

/// The multifamily fixture with a `<PartitionWallMass>` declaration injected
/// into its `<Enclosure>` extension.
fn multifamily_with_partition_wall_mass(declaration: &str) -> String {
    std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads")
        .replacen(
            "<Enclosure>",
            &format!("<Enclosure><extension>{declaration}</extension>"),
            1,
        )
}

/// A tracing subscriber counting WARN events whose `boundary_id` field names
/// the requested boundary, so a test can observe the boundary's fallback log
/// without depending on the message wording.
struct BoundaryWarnCounter {
    boundary_id: &'static str,
    count: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct BoundaryIdField(String);

impl tracing::field::Visit for BoundaryIdField {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "boundary_id" {
            self.0 = format!("{value:?}");
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "boundary_id" {
            self.0 = value.to_string();
        }
    }
}

impl tracing::Subscriber for BoundaryWarnCounter {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut field = BoundaryIdField::default();
        event.record(&mut field);
        if field.0 == self.boundary_id {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

/// A zero-sized subscriber that keeps every WARN callsite enabled for the
/// whole test binary. `boundary_warn_log_count` installs its per-test counter
/// with `set_default`, but a sibling test thread that registers the shared
/// `tracing::warn!` callsite first would otherwise cache `Interest::never()`
/// from the absent global subscriber and silence the counter.
struct GlobalWarnInterest;

impl tracing::Subscriber for GlobalWarnInterest {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn clone_span(&self, id: &tracing::span::Id) -> tracing::span::Id {
        id.clone()
    }
}

/// Install `GlobalWarnInterest` once, then rebuild the callsite interest cache
/// so a WARN callsite registered before the global subscriber existed is
/// re-enabled rather than staying cached as disabled.
fn ensure_global_warn_interest() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(GlobalWarnInterest)
            .expect("resolved_model installs its global WARN subscriber once");
        tracing::callsite::rebuild_interest_cache();
    });
}

/// Resolve `building`'s boundary inputs through the real conversion path.
fn resolve_boundary_inputs(
    building: &hares_input::hpxml::Building,
) -> Vec<hares_envelope::BoundaryInput> {
    use hares_core::dwelling::building_to_boundary_inputs;

    let defaults = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");
    building_to_boundary_inputs(building, building.zones.len(), &defaults, 2.0, 10.0, 10.0)
        .expect("the boundary inputs resolve")
}

/// Run `operation` while counting WARN events that name `boundary_id`.
fn boundary_warn_log_count_during<T>(
    boundary_id: &'static str,
    operation: impl FnOnce() -> T,
) -> (usize, T) {
    use std::sync::Arc;

    ensure_global_warn_interest();
    let subscriber = Arc::new(BoundaryWarnCounter {
        boundary_id,
        count: std::sync::atomic::AtomicUsize::new(0),
    });
    let output = {
        let _guard = tracing::subscriber::set_default(subscriber.clone());
        operation()
    };
    let count = subscriber.count.load(std::sync::atomic::Ordering::SeqCst);
    (count, output)
}

/// Count the WARN events naming `boundary_id` while `building`'s boundary
/// inputs are resolved through the real conversion path.
fn boundary_warn_log_count_for_building(
    building: &hares_input::hpxml::Building,
    boundary_id: &'static str,
) -> usize {
    boundary_warn_log_count_during(boundary_id, || resolve_boundary_inputs(building)).0
}

/// Count the WARN events naming `boundary_id` while `xml`'s boundary inputs
/// are resolved through the real conversion path.
fn boundary_warn_log_count(xml: &str, boundary_id: &'static str) -> usize {
    let building = hares_input::hpxml::building::parse_building(xml).expect("the fixture parses");
    boundary_warn_log_count_for_building(&building, boundary_id)
}

/// An exterior opaque wall with no declared R, no nominal R layers, no
/// material layers, and a LUT name that matches no row: the genuine
/// 2.5 m2*K/W default-R fallback.
fn genuine_missing_r_boundary() -> hares_input::hpxml::Boundary {
    use hares_input::hpxml::{Boundary, BoundaryType};

    Boundary {
        exterior_override: None,
        id: "genuine-missing-r".to_string(),
        boundary_type: BoundaryType::Wall,
        area_m2: 20.0,
        azimuth_deg: Some(180.0),
        assembly_r_value_m2_k_w: None,
        r_value_layers_m2_k_w: Vec::new(),
        interior: hares_types::ZoneRef::modelled("conditioned"),
        exterior: hares_types::ZoneRef::Outdoor,
        material_layers: Vec::new(),
        construction_type: None,
        finish_type: None,
        insulation_details: None,
        has_radiant_barrier: false,
        solar_absorptance: None,
        emittance: None,
        tilt_deg: Some(90.0),
        lut_boundary_name: Some("__test_no_match__".to_string()),
        partition_finish: None,
        conductive_door_link: None,
        floor_or_ceiling: None,
        framing_factor: None,
        perimeter_m: None,
        perimeter_insulation_r_m2_k_w: None,
        foundation_depth_m: None,
        slab_spec: None,
        foundation_wall_spec: None,
        subsurface_area_m2: 0.0,
    }
}

#[cfg(feature = "observe")]
fn default_r_fallback_count_for_building(building: &hares_input::hpxml::Building) -> usize {
    use hares_core::dwelling::building_to_zone_inputs;
    use hares_envelope::boundary_rc::{
        InteriorLwrMethod, assemble_building_rc, derive_zone_capacitances,
    };

    let n_zones = building.zones.len();
    let zone_inputs = building_to_zone_inputs(building, n_zones);
    let boundary_inputs = resolve_boundary_inputs(building);
    let zone_caps = derive_zone_capacitances(
        &zone_inputs,
        hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
    )
    .expect("the zone capacitances derive");
    let (_rc, diagnostics) = assemble_building_rc(
        &boundary_inputs,
        n_zones,
        &zone_caps,
        InteriorLwrMethod::StarMesh,
    )
    .expect("the RC network assembles");
    diagnostics.default_r_fallback_count
}

#[cfg(feature = "observe")]
fn default_r_fallback_count(xml: &str) -> usize {
    let building = hares_input::hpxml::building::parse_building(xml).expect("the fixture parses");
    default_r_fallback_count_for_building(&building)
}

/// A declared-default PartitionWallMass parses to the same building an
/// absent one does, and the interior wall takes the shipped `Interior Wall`
/// row in the assembled network.
#[test]
fn partition_wall_mass_declared_default_keeps_the_building_bit_identical() {
    let absent_xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads");
    let declared_xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>1.0</AreaFraction>\
         <InteriorFinish><Type>gypsum board</Type><Thickness>0.5</Thickness></InteriorFinish>\
         </PartitionWallMass>",
    );

    // The resolved geometry and warnings are the same values: the default
    // declaration changes no boundary and adds no warning. (`details_xml` is
    // the raw input tree, which carries the declaration itself.)
    let absent = hares_input::hpxml::building::parse_building(&absent_xml)
        .expect("the unedited fixture parses");
    let declared = hares_input::hpxml::building::parse_building(&declared_xml)
        .expect("the declared-default fixture parses");
    assert_eq!(
        absent.boundaries, declared.boundaries,
        "a declared-default PartitionWallMass must leave every boundary unchanged"
    );
    assert_eq!(
        absent.parse_warnings, declared.parse_warnings,
        "a declared-default PartitionWallMass must add no warning"
    );

    let caps = assembled_boundary_capacitances(&declared_xml);
    let wall = capacitance_of(&caps, "interior_wall");
    assert!(
        (wall.full_kj_m2k - 25.981_479_309_632_4).abs() < 1e-6,
        "the default interior wall must take the shipped Interior Wall row, got {}",
        wall.full_kj_m2k
    );
    assert!(
        (wall.wired_kj_m2k - 12.990_739_654_816_2).abs() < 1e-6,
        "the same-zone cut must keep the interior half, got {}",
        wall.wired_kj_m2k
    );
}

/// A non-default gypsum thickness derives the symmetric stack from the loaded
/// LUT rows, and the real dwelling's wired partition mass carries it end to end.
#[test]
fn partition_wall_mass_non_default_thickness_scales_the_wired_partition_mass() {
    let xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type>\
         <Thickness>1.0</Thickness></InteriorFinish></PartitionWallMass>",
    );
    let caps = assembled_boundary_capacitances(&xml);
    let wall = capacitance_of(&caps, "interior_wall");

    // 1.0 in gypsum on each face around the shipped stud cavity:
    // 2 * 801 * 837.4 * 0.0254 / 1000 + 83.034 * 1211.674 * 0.0889 / 1000.
    let expected_full_kj_m2k = 43.018_717_269_632_404;
    assert!(
        (wall.full_kj_m2k - expected_full_kj_m2k).abs() < 1e-6,
        "the derived stack's full mass must be {expected_full_kj_m2k} kJ/m2K, got {}",
        wall.full_kj_m2k
    );
    assert!(
        (wall.wired_kj_m2k - expected_full_kj_m2k / 2.0).abs() < 1e-6,
        "the symmetric stack's same-zone cut must keep half, got {}",
        wall.wired_kj_m2k
    );

    // The built dwelling's read-back reports the same full stack, so the
    // non-default partition wall is wired into the real assembly.
    let (_dir, path) = write_hpxml(&xml);
    let dwelling =
        Dwelling::from_config(config(&path)).expect("the edited multifamily dwelling builds");
    let model = dwelling.resolved_model();
    let boundary = model
        .boundaries
        .iter()
        .find(|b| b.id == "interior_wall")
        .expect("interior_wall is in the read-back");
    assert!(
        (boundary.c_j_k / boundary.area_m2 / 1000.0 - expected_full_kj_m2k).abs() < 1e-6,
        "the dwelling's read-back must carry the derived stack, got {}",
        boundary.c_j_k / boundary.area_m2 / 1000.0
    );

    // The derived stack satisfies the same identity as the default LUT path:
    // the read-back's kept layers plus films match the effective
    // resistance to 1e-12 relative.
    let layers: f64 = boundary.layers.iter().map(|l| l.r_m2k_w).sum();
    let expected_r = layers + boundary.films_m2k_w;
    let relative = ((expected_r - boundary.r_effective_m2k_w) / boundary.r_effective_m2k_w).abs();
    assert!(
        relative <= 1e-12,
        "the derived stack's layers plus films must equal the effective \
         resistance {} to 1e-12 relative, got {relative}",
        boundary.r_effective_m2k_w
    );
}

/// Neither the shipped LUT-row partition wall nor a non-default derived stack
/// takes the 2.5 m2*K/W default-R fallback: both resolve their own
/// resistance, so neither emits the missing-R fallback warning.
#[test]
fn partition_wall_mass_stacks_do_not_emit_the_missing_r_fallback_log() {
    let default = boundary_warn_log_count(
        &multifamily_with_partition_wall_mass(
            "<PartitionWallMass><AreaFraction>1.0</AreaFraction></PartitionWallMass>",
        ),
        "interior_wall",
    );
    let non_default = boundary_warn_log_count(
        &multifamily_with_partition_wall_mass(
            "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type>\
             <Thickness>1.0</Thickness></InteriorFinish></PartitionWallMass>",
        ),
        "interior_wall",
    );
    assert_eq!(
        default, 0,
        "the shipped interior wall resolves the Interior Wall LUT row and must not fall back"
    );
    assert_eq!(
        non_default, 0,
        "the non-default stack must not emit the missing-R fallback"
    );
}

/// An unrepresented finish's fallback warning reaches the built dwelling's
/// warning log, not just the parsed building's.
#[test]
fn partition_wall_mass_unrepresented_finish_warning_reaches_the_dwelling() {
    let xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><InteriorFinish><Type>plaster</Type></InteriorFinish>\
         </PartitionWallMass>",
    );
    let (_dir, path) = write_hpxml(&xml);
    let mut dwelling =
        Dwelling::from_config(config(&path)).expect("the edited multifamily dwelling builds");
    let warnings = dwelling.take_warnings();
    assert!(
        warnings.iter().any(|warning| {
            warning.source.as_ref() == "hpxml"
                && warning.message.contains("PartitionWallMass")
                && warning.message.contains("plaster")
        }),
        "the unrepresented-finish warning must reach the dwelling log, got {warnings:?}"
    );
}

/// Under observe, the non-default partition wall's derived stack is not a
/// default-R fallback, and the count is non-vacuous: a genuine missing-R
/// boundary raises it.
#[cfg(feature = "observe")]
#[test]
fn partition_wall_mass_non_default_finish_does_not_increment_the_default_r_fallback_count() {
    let xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type>\
         <Thickness>1.0</Thickness></InteriorFinish></PartitionWallMass>",
    );
    let mut building =
        hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
    assert_eq!(
        default_r_fallback_count_for_building(&building),
        0,
        "the non-default partition wall's derived stack must not count as a default-R fallback"
    );
    building.boundaries.push(genuine_missing_r_boundary());
    assert_eq!(
        default_r_fallback_count_for_building(&building),
        1,
        "adding a genuine missing-R boundary must increment default_r_fallback_count"
    );
}

/// A boundary with no declared R, no nominal R layers, no usable material
/// layers, and a LUT miss genuinely takes the 2.5 m2*K/W default and must
/// emit the missing-R fallback warning exactly once.
#[test]
fn genuine_missing_r_fallback_emits_the_missing_r_warning_log() {
    let xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads");
    let mut building =
        hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
    building.boundaries.push(genuine_missing_r_boundary());
    assert_eq!(
        boundary_warn_log_count_for_building(&building, "genuine-missing-r"),
        1,
        "a genuine missing-R fallback must emit the missing-R warning once"
    );
}

/// A same-zone stack with no usable layer is rejected by assembly rather than
/// taking the non-same-zone lumped fallback, so conversion must not warn or
/// mark its input as a default-R fallback.
#[test]
fn rejected_same_zone_stack_does_not_report_default_r_fallback() {
    use hares_core::dwelling::building_to_zone_inputs;
    use hares_envelope::boundary_rc::{
        InteriorLwrMethod, assemble_building_rc, derive_zone_capacitances,
    };
    use hares_input::hpxml::MaterialLayer;

    let xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads");
    let mut building =
        hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
    let mut boundary = genuine_missing_r_boundary();
    boundary.id = "invalid-party-wall".to_string();
    boundary.exterior = hares_types::ZoneRef::modelled("conditioned");
    boundary.material_layers.push(MaterialLayer {
        thickness_m: 0.02,
        conductivity_w_m_k: 0.0,
        density_kg_m3: 545.0,
        specific_heat_j_kg_k: 1215.0,
    });
    let boundary_idx = building.boundaries.len();
    building.boundaries.push(boundary);

    let (warning_count, (_inputs, assembly_error)) =
        boundary_warn_log_count_during("invalid-party-wall", || {
            let inputs = resolve_boundary_inputs(&building);
            let zone_inputs = building_to_zone_inputs(&building, building.zones.len());
            let zone_caps = derive_zone_capacitances(
                &zone_inputs,
                hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
            )
            .expect("the zone capacitances derive");
            let assembly_error = match assemble_building_rc(
                &inputs,
                building.zones.len(),
                &zone_caps,
                InteriorLwrMethod::StarMesh,
            ) {
                Ok(_) => panic!("the unusable same-zone stack must be rejected"),
                Err(error) => error,
            };
            (inputs, assembly_error)
        });

    assert!(
        assembly_error.contains(&format!("boundary {boundary_idx}"))
            && assembly_error.contains("material-layer definitions"),
        "assembly must reject the invalid stack with its boundary identity: {assembly_error}"
    );
    #[cfg(feature = "observe")]
    assert!(
        !_inputs[boundary_idx].used_default_r,
        "a rejected same-zone stack never takes the lumped default-R fallback"
    );
    assert_eq!(
        warning_count, 0,
        "a rejected same-zone stack must not emit the default-R warning"
    );
}

/// A zero-area foundation wall is a supported parser placeholder that RC
/// assembly skips, so it neither takes nor reports the lumped default-R fallback.
#[test]
fn skipped_zero_area_boundary_does_not_report_default_r_fallback() {
    use hares_input::hpxml::BoundaryType;

    let xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads");
    let mut building =
        hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
    let mut boundary = genuine_missing_r_boundary();
    boundary.id = "zero-area-foundation".to_string();
    boundary.boundary_type = BoundaryType::FoundationWall;
    boundary.exterior = hares_types::ZoneRef::Ground;
    boundary.area_m2 = 0.0;
    let _boundary_idx = building.boundaries.len();
    building.boundaries.push(boundary);

    let (warning_count, _inputs) = boundary_warn_log_count_during("zero-area-foundation", || {
        resolve_boundary_inputs(&building)
    });
    assert_eq!(
        warning_count, 0,
        "a boundary the assembly skips must not emit the default-R warning"
    );
    #[cfg(feature = "observe")]
    {
        assert!(
            !_inputs[_boundary_idx].used_default_r,
            "a zero-area boundary never takes the lumped default-R fallback"
        );
        assert_eq!(
            default_r_fallback_count_for_building(&building),
            0,
            "a skipped boundary must not increment default_r_fallback_count"
        );
    }
}

/// Conversion-time validation failures return before any default is wired,
/// so none of the fail-closed guards may emit the fallback warning.
#[test]
fn failed_boundary_resolution_does_not_emit_default_r_warning() {
    use hares_core::dwelling::building_to_boundary_inputs;
    use hares_input::hpxml::Boundary;

    let xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads");
    let base = hares_input::hpxml::building::parse_building(&xml).expect("the fixture parses");
    let defaults = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");

    let mut missing_u = base.clone();
    missing_u.windows[0].u_factor_w_m2_k = None;

    let mut party_lut_miss = base.clone();
    party_lut_miss.boundaries.push(Boundary {
        exterior_override: None,
        id: "party-lut-miss".to_string(),
        exterior: hares_types::ZoneRef::modelled("conditioned"),
        ..genuine_missing_r_boundary()
    });

    let mut steel_frame = base.clone();
    steel_frame.boundaries.push(Boundary {
        exterior_override: None,
        id: "steel-frame-miss".to_string(),
        construction_type: Some("SteelFrame".to_string()),
        ..genuine_missing_r_boundary()
    });

    let mut declared_below_films = base;
    declared_below_films.boundaries.push(Boundary {
        exterior_override: None,
        id: "declared-below-films".to_string(),
        assembly_r_value_m2_k_w: Some(0.0),
        lut_boundary_name: Some("Interior Wall".to_string()),
        ..genuine_missing_r_boundary()
    });

    for (boundary_id, building) in [
        ("Window1", missing_u),
        ("party-lut-miss", party_lut_miss),
        ("steel-frame-miss", steel_frame),
        ("declared-below-films", declared_below_films),
    ] {
        let (warning_count, result) = boundary_warn_log_count_during(boundary_id, || {
            building_to_boundary_inputs(&building, building.zones.len(), &defaults, 2.0, 10.0, 10.0)
        });
        assert!(
            result.is_err(),
            "{boundary_id}: the invalid boundary must fail closed"
        );
        assert_eq!(
            warning_count, 0,
            "{boundary_id}: a rejected boundary must not emit the default-R warning"
        );
    }
}

/// LUT-backed boundaries (interior wall, furniture mass) and fenestration
/// boundaries with U-factors never use the 2.5 m2*K/W default-R fallback and
/// must not emit the missing-R fallback warning.
#[test]
fn lut_and_fenestration_boundaries_do_not_emit_missing_r_fallback_log() {
    let xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>1.0</AreaFraction></PartitionWallMass>",
    );
    for boundary_id in ["interior_wall", "furniture_mass", "Window1"] {
        assert_eq!(
            boundary_warn_log_count(&xml, boundary_id),
            0,
            "{boundary_id} resolves its own thermal resistance and must not emit \
             the default-R fallback warning"
        );
    }
}

/// Under observe, a dwelling whose boundaries are all backed by declared R,
/// LUT rows, or window U-factors must report zero default-R fallbacks.
#[cfg(feature = "observe")]
#[test]
fn lut_and_fenestration_boundaries_do_not_increment_default_r_fallback_count() {
    let xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>1.0</AreaFraction></PartitionWallMass>",
    );
    assert_eq!(
        default_r_fallback_count(&xml),
        0,
        "LUT-backed and fenestration boundaries must not increment default_r_fallback_count"
    );
}

/// Untrusted HPXML inputs that would drive excessive same-zone diurnal
/// subdivision must fail closed during parsing, boundary conversion, or RC
/// assembly instead of allocating an unbounded node chain: covers
/// `PartitionWallMass/InteriorFinish/Thickness`, an explicit party-wall
/// material `<Layer>`, and a party wall's scaled `<AssemblyEffectiveRValue>`.
#[test]
fn excessive_same_zone_subdivision_from_hpxml_fails_closed() {
    use hares_core::dwelling::{building_to_boundary_inputs, building_to_zone_inputs};
    use hares_envelope::boundary_rc::{
        InteriorLwrMethod, assemble_building_rc, derive_zone_capacitances,
    };

    let defaults = hares_input::DefaultsStore::load(&project_root().join("python/hares/defaults"))
        .expect("the defaults tree loads");
    let base_xml = std::fs::read_to_string(fixture("base-bldgtype-multifamily.xml"))
        .expect("the multifamily fixture reads");

    // Each input is sized to produce ~740-990 sub-layers (~4-8 MB) if
    // unguarded: well above any physical same-zone subdivision cap while
    // staying bounded and fast in the standing test suite.
    let partition_xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type>\
         <Thickness>1000</Thickness></InteriorFinish></PartitionWallMass>",
    );
    let explicit_party_layer_xml = base_xml.replacen(
        "<AssemblyEffectiveRValue>4.0</AssemblyEffectiveRValue>",
        "<Layer><Thickness units=\"m\">40.0</Thickness>\
         <Conductivity units=\"W/m-K\">0.16</Conductivity>\
         <Density units=\"kg/m3\">801.0</Density>\
         <SpecificHeat units=\"J/kg-K\">837.4</SpecificHeat></Layer>",
        1,
    );
    assert_ne!(
        explicit_party_layer_xml, base_xml,
        "Wall2's AssemblyEffectiveRValue must be replaced in the fixture"
    );
    let scaled_party_r_xml = base_xml.replacen(
        "<AssemblyEffectiveRValue>4.0</AssemblyEffectiveRValue>",
        "<AssemblyEffectiveRValue>1000000.0</AssemblyEffectiveRValue>",
        1,
    );

    let cases = [
        (
            "partition_wall_mass_thickness",
            "interior_wall",
            partition_xml,
        ),
        (
            "explicit_party_wall_layer",
            "Wall2",
            explicit_party_layer_xml,
        ),
        ("scaled_party_wall_assembly_r", "Wall2", scaled_party_r_xml),
    ];

    let mut failures = Vec::new();
    for (label, boundary_id, xml) in cases {
        let Ok(building) = hares_input::hpxml::building::parse_building(&xml) else {
            continue;
        };
        let n_zones = building.zones.len();
        let Ok(boundary_inputs) =
            building_to_boundary_inputs(&building, n_zones, &defaults, 2.0, 10.0, 10.0)
        else {
            continue;
        };
        let zone_inputs = building_to_zone_inputs(&building, n_zones);
        let zone_caps = derive_zone_capacitances(
            &zone_inputs,
            hares_physics::constants::SEA_LEVEL_PRESSURE_PA,
        )
        .expect("the zone capacitances derive");
        let bd_idx = building
            .boundaries
            .iter()
            .position(|b| b.id == boundary_id)
            .expect("the target boundary exists");
        match assemble_building_rc(
            &boundary_inputs,
            n_zones,
            &zone_caps,
            InteriorLwrMethod::StarMesh,
        ) {
            Ok((_rc, diagnostics)) => {
                let n_nodes = diagnostics
                    .boundaries
                    .iter()
                    .find(|d| d.boundary_idx == bd_idx)
                    .map(|d| d.n_rc_nodes)
                    .unwrap_or(0);
                failures.push(format!(
                    "{label}: assembled {n_nodes} RC nodes for '{boundary_id}' (boundary {bd_idx}) \
                     instead of failing closed"
                ));
            }
            Err(err) if !err.contains(&format!("boundary {bd_idx}")) => {
                failures.push(format!(
                    "{label}: assembly error did not identify boundary {bd_idx}: {err}"
                ));
            }
            Err(_) => {}
        }
    }
    assert!(
        failures.is_empty(),
        "excessive same-zone HPXML inputs must fail closed:\n{}",
        failures.join("\n")
    );
}

/// Overriding the `Interior Wall,Standard` material rows through the
/// production `DefaultsStore` loader must drive default, non-default gypsum,
/// and bare-stud `PartitionWallMass` constructions alike, rather than leaving
/// non-default declarations on a hand-copied set of constants.
#[test]
fn partition_wall_mass_derives_materials_from_defaults_store() {
    use std::collections::BTreeMap;

    let defaults_dir = project_root().join("python/hares/defaults");
    let materials_path = defaults_dir.join("envelope/Envelope Materials.csv");
    let original_csv =
        std::fs::read_to_string(&materials_path).expect("Envelope Materials.csv reads");

    // Double resistance and capacitance on all three `Interior Wall,Standard`
    // rows. Also double each gypsum row's thickness and the core row's density,
    // preserving C = rho * cp * thickness / 1000. The partition lookup has one
    // Standard variant and no declared R, so these edits do not change row selection.
    let mut replaced_rows = 0usize;
    let overridden_csv: String = original_csv
        .lines()
        .map(|line| {
            let trimmed = line.trim_end_matches('\r');
            if trimmed.starts_with("Interior Wall,Standard,") {
                replaced_rows += 1;
                let mut cols: Vec<String> = trimmed.split(',').map(str::to_string).collect();
                let resistance: f64 = cols[10].parse().expect("resistance column parses");
                let cap_kj: f64 = cols[11].parse().expect("capacitance column parses");
                cols[10] = format!("{}", resistance * 2.0);
                cols[11] = format!("{}", cap_kj * 2.0);
                if cols[5].contains("GYPSUM BOARD") {
                    let thickness: f64 = cols[6].parse().expect("thickness column parses");
                    cols[6] = format!("{}", thickness * 2.0);
                } else {
                    let density: f64 = cols[8].parse().expect("density column parses");
                    cols[8] = format!("{}", density * 2.0);
                }
                cols.join(",")
            } else {
                trimmed.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_eq!(
        replaced_rows, 3,
        "expected three Interior Wall,Standard rows in Envelope Materials.csv"
    );

    let mut overrides = BTreeMap::new();
    overrides.insert(
        "envelope/Envelope Materials.csv".to_string(),
        InputSource::Text(overridden_csv.into()),
    );
    let overridden_defaults =
        hares_input::DefaultsStore::load_with_overrides(&defaults_dir, &overrides)
            .expect("the overridden defaults tree loads");
    let partition_layers = |xml: &str| {
        let building =
            hares_input::hpxml::building::parse_building(xml).expect("the fixture parses");
        let boundary_idx = building
            .boundaries
            .iter()
            .position(|boundary| boundary.id == "interior_wall")
            .expect("the partition boundary exists");
        hares_core::dwelling::building_to_boundary_inputs(
            &building,
            building.zones.len(),
            &overridden_defaults,
            2.0,
            10.0,
            10.0,
        )
        .expect("the boundary inputs resolve")[boundary_idx]
            .precomputed_rc
            .clone()
    };
    let assert_resistances = |layers: &[hares_envelope::PrecomputedRCLayer], expected: &[f64]| {
        assert_eq!(layers.len(), expected.len());
        for (layer, expected) in layers.iter().zip(expected) {
            assert_eq!(
                layer.resistance_m2_k_w.to_bits(),
                expected.to_bits(),
                "the loaded row's resistance must reach the partition construction"
            );
        }
    };

    // 1. Default (0.5 in gypsum): baseline check confirming the override reaches
    //    the assembled `interior_wall`.
    let default_xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><AreaFraction>1.0</AreaFraction>\
         <InteriorFinish><Type>gypsum board</Type><Thickness>0.5</Thickness></InteriorFinish>\
         </PartitionWallMass>",
    );
    let default_caps =
        assembled_boundary_capacitances_with_defaults(&default_xml, &overridden_defaults);
    let default_wall = capacitance_of(&default_caps, "interior_wall");
    let expected_default_full_kj_m2k = 2.0 * (2.0 * 8.518_618_98 + 8.944_241_35);
    assert!(
        (default_wall.full_kj_m2k - expected_default_full_kj_m2k).abs() < 1e-4,
        "default partition wall must pick up overridden Interior Wall CSV rows: \
         expected {expected_default_full_kj_m2k}, got {}",
        default_wall.full_kj_m2k
    );
    assert_resistances(
        &partition_layers(&default_xml),
        &[2.0 * 0.07923, 2.0 * 0.2269, 2.0 * 0.07923],
    );

    let mut failures = Vec::new();

    // 2. Non-default gypsum (1.0 in): the declaration now equals the overridden
    //    gypsum row's thickness, so both faces must use that row unscaled. This
    //    proves the scale denominator comes from DefaultsStore too.
    let thick_xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><InteriorFinish><Type>gypsum board</Type>\
         <Thickness>1.0</Thickness></InteriorFinish></PartitionWallMass>",
    );
    let thick_caps =
        assembled_boundary_capacitances_with_defaults(&thick_xml, &overridden_defaults);
    let thick_wall = capacitance_of(&thick_caps, "interior_wall");
    let expected_thick_full_kj_m2k = expected_default_full_kj_m2k;
    if (thick_wall.full_kj_m2k - expected_thick_full_kj_m2k).abs() >= 1e-4 {
        failures.push(format!(
            "1.0 in gypsum: expected {expected_thick_full_kj_m2k} kJ/(m2*K), got {}",
            thick_wall.full_kj_m2k
        ));
    }
    assert_resistances(
        &partition_layers(&thick_xml),
        &[2.0 * 0.07923, 2.0 * 0.2269, 2.0 * 0.07923],
    );

    // 3. Bare stud (`Type = none`): stud cavity alone, derived from the loaded
    //    DefaultsStore.
    let bare_xml = multifamily_with_partition_wall_mass(
        "<PartitionWallMass><InteriorFinish><Type>none</Type></InteriorFinish>\
         </PartitionWallMass>",
    );
    let bare_caps = assembled_boundary_capacitances_with_defaults(&bare_xml, &overridden_defaults);
    let bare_wall = capacitance_of(&bare_caps, "interior_wall");
    let expected_bare_full_kj_m2k = 2.0 * 8.944_241_35;
    if (bare_wall.full_kj_m2k - expected_bare_full_kj_m2k).abs() >= 1e-4 {
        failures.push(format!(
            "bare stud: expected {expected_bare_full_kj_m2k} kJ/(m2*K), got {}",
            bare_wall.full_kj_m2k
        ));
    }
    assert_resistances(&partition_layers(&bare_xml), &[2.0 * 0.2269]);

    assert!(
        failures.is_empty(),
        "non-default partition wall constructions must derive material properties from \
         DefaultsStore:\n{}",
        failures.join("\n")
    );
}

// ===========================================================================
// Envelope LUT provenance through the real dwelling and blueprint
// ===========================================================================

/// The LUT provenance the read-back attaches: a LUT-backed opaque boundary
/// carries its selected row's provenance, while a window, a slab, and a
/// ground-coupled foundation wall carry none. The blueprint's `validate()`
/// returns the same read-back.
#[test]
fn resolved_boundary_lut_provenance_attaches_only_to_lut_backed_boundaries() {
    let cfg = config(&fixture("base.xml"));
    let dwelling = Dwelling::from_config(cfg.clone()).expect("the base dwelling builds");
    let model = dwelling.resolved_model();
    let boundary = |id: &str| {
        model
            .boundaries
            .iter()
            .find(|boundary| boundary.id == id)
            .unwrap_or_else(|| panic!("'{id}' is in the read-back"))
    };
    let foundation = boundary("FoundationWall1");
    assert!(
        foundation.lut.is_none(),
        "a ground-coupled foundation wall bypasses the LUT"
    );
    assert_eq!(
        foundation.r_source,
        RValueSource::KivaFoundationWall,
        "the wall resolves through the Kiva 2D ground model"
    );
    assert_eq!(foundation.r_source.label(), "Kiva 2D foundation wall");
    assert!(
        !foundation.layers.is_empty(),
        "the Kiva wall keeps its real construction layers"
    );
    assert!(
        boundary("Window1").lut.is_none(),
        "a window bypasses the LUT"
    );
    assert!(
        boundary("Slab1").lut.is_none(),
        "a slab takes the Kiva ground path"
    );

    let blueprint = DwellingBlueprint::from_config(cfg).expect("the blueprint builds");
    let validated = blueprint.validate().expect("the blueprint validates");
    assert_eq!(
        &validated, model,
        "the blueprint read-back equals the dwelling's"
    );
    let foundation = validated
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "FoundationWall1")
        .expect("FoundationWall1 is in the blueprint read-back");
    assert!(
        foundation.lut.is_none(),
        "the blueprint read-back carries no LUT provenance for the ground wall"
    );
}

/// The simulation setting reaches the production assembly path: the ISO 13370
/// foundation wall raises no construction-table warning, so the default policy
/// and strict mode both accept the base fixture, while strict mode still
/// rejects a LUT-backed boundary with an unmatched filter.
#[test]
fn strict_envelope_lut_config_controls_real_dwelling_assembly() {
    let relaxed = Dwelling::from_config(config(&fixture("base.xml")))
        .expect("the default policy accepts the Kiva foundation wall");
    assert!(
        !relaxed.resolved_model().warnings.iter().any(|warning| {
            warning.source.as_ref() == "envelope"
                && warning.message.starts_with("envelope_lut")
                && warning.message.contains("FoundationWall")
        }),
        "the Kiva foundation wall raises no construction-table warning"
    );

    let mut strict = config(&fixture("base.xml"));
    strict.settings.sim_config.strict_envelope_lut = true;
    Dwelling::from_config(strict).expect("strict mode accepts the Kiva foundation wall");

    // A LUT-backed boundary with an unmatched filter still fails closed under
    // the strict policy and reports the relaxed warning under the default one.
    use hares_core::dwelling::convert_building_boundaries;
    use hares_input::{DefaultsStore, LutFilterPolicy};
    let root = project_root();
    let defaults =
        DefaultsStore::load(&root.join("python/hares/defaults")).expect("the defaults tree loads");
    let xml =
        std::fs::read_to_string(root.join("tests/fixtures/resstock/2025.1/bldg0176227/home.xml"))
            .expect("the fixture reads");
    let building = hares_input::hpxml::parse_hpxml_str(&xml).expect("the fixture parses");
    let zones = building.zones.len().max(1);
    let relaxed = convert_building_boundaries(
        &building,
        zones,
        &defaults,
        2.0,
        10.0,
        10.0,
        LutFilterPolicy::RelaxAndWarn,
    )
    .expect("the relaxed policy converts the fixture");
    assert!(
        relaxed.warnings.iter().any(|warning| {
            warning.message.starts_with("envelope_lut.unmatched_filter")
                && warning.message.contains("Roof1")
        }),
        "the relaxed policy reports the unmatched roof filter"
    );
    let error = convert_building_boundaries(
        &building,
        zones,
        &defaults,
        2.0,
        10.0,
        10.0,
        LutFilterPolicy::FailClosed,
    )
    .expect_err("strict mode must reject the unmatched roof filter");
    let message = error.to_string();
    for needle in ["Roof1", "Flat", "available values"] {
        assert!(
            message.contains(needle),
            "the strict assembly error must name {needle}: {message}"
        );
    }
}

/// A boundary whose resistance comes from explicit material layers carries no
/// LUT provenance: the LUT path is skipped entirely.
#[test]
fn explicit_material_layer_boundaries_carry_no_lut_provenance() {
    let xml = furnace_without_heating_capacity_hpxml().replace(
        "<AssemblyEffectiveRValue>13.0</AssemblyEffectiveRValue>",
        "<Layer><Thickness units=\"m\">0.09</Thickness>\
         <Conductivity units=\"W/m-K\">0.05</Conductivity>\
         <Density units=\"kg/m3\">500.0</Density>\
         <SpecificHeat units=\"J/kg-K\">900.0</SpecificHeat></Layer>",
    );
    let (_dir, hpxml_path) = write_hpxml(&xml);
    let dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("the explicit-layer dwelling builds");
    let model = dwelling.resolved_model();
    let material = model
        .boundaries
        .iter()
        .filter(|boundary| boundary.r_source == RValueSource::MaterialLayers)
        .collect::<Vec<_>>();
    assert!(
        !material.is_empty(),
        "the synthetic wall declares explicit material layers"
    );
    for boundary in material {
        assert!(
            boundary.lut.is_none(),
            "boundary '{}' declares explicit layers and must not carry LUT provenance",
            boundary.id
        );
    }
}

/// Mirror `dir` under `into` with per-file symlinks, so a test can replace
/// one file without copying the (large) defaults tree.
fn symlink_tree(dir: &Path, into: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let source = entry.path();
        let target = into.join(&name);
        if source.is_dir() {
            std::fs::create_dir_all(&target)?;
            symlink_tree(&source, &target)?;
        } else {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&source, &target)?;
            #[cfg(not(unix))]
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
}

/// A defaults directory overlaying the shipped tree with a replacement for
/// the `(Interior Wall, Standard)` row and its material block: an appended
/// same-key row wins via `OverlayLastRow`, and the replaced layers change the
/// assembled RC.
fn overlaid_interior_wall_defaults() -> (tempfile::TempDir, PathBuf) {
    let repo = project_root().join("python/hares/defaults");
    let temp = tempfile::TempDir::new().expect("temp dir");
    symlink_tree(&repo, temp.path()).expect("the defaults tree mirrors");

    let boundary_types_path = temp.path().join("envelope/Envelope Boundary Types.csv");
    std::fs::remove_file(&boundary_types_path).expect("remove the boundary types symlink");
    let mut boundary_types =
        std::fs::read_to_string(repo.join("envelope/Envelope Boundary Types.csv"))
            .expect("the boundary types CSV reads");
    boundary_types.push_str("Interior Wall,Standard,,,,overlay,3.0\n");
    std::fs::write(&boundary_types_path, boundary_types).expect("write the boundary types CSV");

    let materials_path = temp.path().join("envelope/Envelope Materials.csv");
    std::fs::remove_file(&materials_path).expect("remove the materials symlink");
    let materials = std::fs::read_to_string(repo.join("envelope/Envelope Materials.csv"))
        .expect("the materials CSV reads");
    let overlaid: String = materials
        .lines()
        .filter(|line| !line.starts_with("Interior Wall,Standard,"))
        .collect::<Vec<_>>()
        .join("\n");
    let overlaid = format!(
        "{overlaid}\n\
         Interior Wall,Standard,,,,GYPSUM BOARD,0.0127,0.16,801,,0.15846,17.03723796,,837.4\n\
         Interior Wall,Standard,,,,WALL STUD AND CAVITY,0.0889,0.391803,83.034,,0.4538,17.8884827,,1211.674\n\
         Interior Wall,Standard,,,,GYPSUM BOARD REV,0.0127,0.16,801,,0.15846,17.03723796,,837.4\n"
    );
    std::fs::write(&materials_path, overlaid).expect("write the materials CSV");
    let path = temp.path().to_path_buf();
    (temp, path)
}

/// The interior wall's read-back layers as bit patterns, so a change is
/// detected exactly.
fn interior_wall_layers(model: &hares_core::ResolvedModel) -> Vec<(u64, u64)> {
    let boundary = model
        .boundaries
        .iter()
        .find(|boundary| boundary.id == "interior_wall")
        .expect("interior_wall is in the read-back");
    boundary
        .layers
        .iter()
        .map(|layer| (layer.r_m2k_w.to_bits(), layer.c_j_m2k.to_bits()))
        .collect()
}

/// A coherent overlay replacing an existing `(Boundary Name, Boundary Type)`
/// row succeeds in both policies via `OverlayLastRow` and changes the
/// assembled `ResolvedBoundary` RC layers.
#[test]
fn overlay_replacing_an_interior_wall_row_changes_the_resolved_layers_in_both_policies() {
    let baseline = Dwelling::from_config(config(&fixture("base-bldgtype-multifamily.xml")))
        .expect("the baseline multifamily dwelling builds");
    let baseline_layers = interior_wall_layers(baseline.resolved_model());

    let (_temp, defaults_dir) = overlaid_interior_wall_defaults();
    for strict in [false, true] {
        let mut cfg = config(&fixture("base-bldgtype-multifamily.xml"));
        cfg.defaults = DefaultsSource::directory(defaults_dir.clone());
        cfg.settings.sim_config.strict_envelope_lut = strict;
        let dwelling = Dwelling::from_config(cfg)
            .unwrap_or_else(|err| panic!("strict={strict}: the overlaid dwelling builds: {err}"));
        let model = dwelling.resolved_model();
        let boundary = model
            .boundaries
            .iter()
            .find(|boundary| boundary.id == "interior_wall")
            .expect("interior_wall is in the read-back");
        let lut = boundary
            .lut
            .as_ref()
            .expect("the overlay row carries provenance");
        assert!(
            matches!(lut.selection, RowSelection::OverlayLastRow { .. }),
            "strict={strict}: the appended same-key row wins via OverlayLastRow, got {:?}",
            lut.selection
        );
        assert_eq!(lut.row.assembly_r_value_m2_k_w, 3.0);
        let overlaid_layers = interior_wall_layers(model);
        assert_ne!(
            overlaid_layers, baseline_layers,
            "strict={strict}: the overlay must change the assembled RC layers"
        );
    }
}

// ---------------------------------------------------------------------------
// Resolved natural ventilation
// ---------------------------------------------------------------------------

fn fixture_dir(name: &str) -> PathBuf {
    project_root().join("tests/fixtures").join(name)
}

/// Build a dwelling through the production `from_hpxml` entry point with the
/// fixture's own schedule and weather.
fn dwelling_from_fixture(hpxml: &Path, schedule: &Path, weather: &Path) -> Dwelling {
    Dwelling::from_hpxml(
        hpxml,
        schedule,
        weather,
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        Duration::minutes(60),
        Duration::hours(1),
        None,
        &project_root().join("python/hares/defaults"),
    )
    .unwrap_or_else(|err| panic!("{}: dwelling builds: {err}", hpxml.display()))
}

/// The parsed building behind a fixture, for the test to check the read-back's
/// geometry against the same inputs the solver assembled from.
fn parsed_building(hpxml: &Path) -> hares_input::hpxml::Building {
    let xml = std::fs::read_to_string(hpxml).expect("the fixture HPXML reads");
    hares_input::hpxml::parse_hpxml_str(&xml).expect("the fixture HPXML parses")
}

/// The read-back's natural-ventilation block mirrors the solver's assembled
/// configuration aperture for aperture: the same scalar config, the same
/// geometry, so the read-back cannot drift from what the physics runs.
fn assert_natural_ventilation_mirrors_solver(dwelling: &Dwelling) {
    let read_back = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the dwelling declares operable windows");
    let config = dwelling
        .thermal_solver()
        .config()
        .primary_natural_ventilation()
        .expect("the solver assembled a natural-ventilation config");
    assert_eq!(read_back.terrain, config.terrain);
    assert_eq!(read_back.open_fraction, config.open_fraction);
    assert_eq!(read_back.close_on_hvac, config.close_on_hvac);
    assert_eq!(read_back.t_base_c, config.policy.t_base_c());
    assert_eq!(
        read_back.max_outdoor_humidity_ratio,
        config.policy.max_outdoor_humidity_ratio()
    );
    assert_eq!(read_back.max_ach, config.max_ach);
    assert_eq!(
        read_back.openings.len(),
        config.openings.len(),
        "the read-back reports every assembled aperture"
    );
    for (resolved, spec) in read_back.openings.iter().zip(&config.openings) {
        assert_eq!(resolved.azimuth_deg, spec.azimuth_deg);
        assert_eq!(resolved.openable_area_m2, spec.openable_area_m2);
        assert_eq!(resolved.height_m, spec.height_m);
        assert_eq!(resolved.z_bot_m, spec.z_bot_m);
        assert_eq!(resolved.side_ratio, spec.side_ratio);
        assert_eq!(resolved.discharge_coefficient, spec.discharge_coefficient);
    }
}

/// A basement window attached to a ground-coupled foundation wall reattaches
/// to the above-grade outdoor sibling, so `build_natural_ventilation_openings`
/// keeps it and the resolved model reports its aperture.
#[test]
fn a_basement_window_wires_an_outdoor_natural_ventilation_opening() {
    let xml = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let window = "<Window><SystemIdentifier id='BasementWindow'/><Area>20.0</Area>\
                  <Azimuth>45</Azimuth><UFactor>0.33</UFactor><SHGC>0.45</SHGC>\
                  <FractionOperable>0.67</FractionOperable>\
                  <AttachedToWall idref='FoundationWall1'/></Window>";
    let xml = xml.replace("</Windows>", &format!("{window}</Windows>"));
    let (_dir, path) = write_hpxml(&xml);
    let dwelling = Dwelling::from_config(config(&path)).expect("the dwelling builds");
    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the dwelling declares operable windows");
    let basement = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 45.0)
        .expect("the basement window produces an aperture");
    let expected = 20.0 * 0.092_903_04 * 0.67 * 0.5;
    assert!(
        (basement.openable_area_m2 - expected).abs() < 1e-12,
        "the basement window's openable area is {expected}, got {}",
        basement.openable_area_m2
    );
}

/// A single-storey HPXML dwelling reports one aperture per operable window on
/// its facade: the default 4 ft height, the neutral side-ratio fallback when
/// no orthogonal wall geometry is available, the exact OpenStudio-HPXML
/// `area * 0.67 * 0.5` openable area, and the sill centred in the storey.
#[test]
fn resolved_model_reports_single_storey_natural_ventilation() {
    let dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    assert_natural_ventilation_mirrors_solver(&dwelling);

    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the base dwelling declares operable windows");
    assert_eq!(
        nv.mode,
        hares_input::NaturalVentilationMode::AutomaticComfort
    );
    assert!(nv.close_on_hvac, "the assembled default closes on HVAC");
    assert_eq!(
        nv.terrain,
        hares_physics::infiltration::TerrainClass::Suburban
    );
    assert_eq!(nv.open_fraction, 0.20);
    assert_eq!(nv.t_base_c, Some(22.778));
    assert_eq!(nv.max_outdoor_humidity_ratio, Some(0.0115));
    assert_eq!(nv.max_ach, 20.0);
    assert_eq!(nv.openings.len(), 4, "one aperture per operable window");

    // The base dwelling's 8 ft ceiling places the 4 ft aperture's sill at
    // the foundation top plus half the leftover storey height.
    let building = parsed_building(&fixture("base.xml"));
    let foundation_top_m = hares_input::hpxml::infiltration_geometry::foundation_top_m(&building)
        .expect("the base dwelling has a foundation top");
    let centered_sill_m = foundation_top_m + (building.ceiling_height_m - 1.2192) / 2.0;
    for opening in &nv.openings {
        assert_eq!(opening.height_source, WindowHeightSource::Default);
        assert_eq!(opening.side_ratio_source, SideRatioSource::Fallback);
        assert!((opening.height_m - 1.2192).abs() < 1e-12);
        assert!(
            (opening.z_bot_m - centered_sill_m).abs() < 1e-12,
            "the default aperture's sill is centred in the storey"
        );
        assert_eq!(opening.side_ratio, 1.0);
        assert_eq!(opening.discharge_coefficient, 0.6);
    }

    // Window1 (108 ft^2, north) and Window2 (72 ft^2, east): the openable area
    // is the window area times the default operable fraction and sash share.
    let north = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 0.0)
        .expect("the north window produced an aperture");
    let expected_north = 108.0 * 0.092_903_04 * 0.67 * 0.5;
    assert!(
        (north.openable_area_m2 - expected_north).abs() < 1e-12,
        "north openable area {} must equal 108 ft^2 * 0.67 * 0.5 = {expected_north}",
        north.openable_area_m2
    );
    let east = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 90.0)
        .expect("the east window produced an aperture");
    let expected_east = 72.0 * 0.092_903_04 * 0.67 * 0.5;
    assert!(
        (east.openable_area_m2 - expected_east).abs() < 1e-12,
        "east openable area {} must equal 72 ft^2 * 0.67 * 0.5 = {expected_east}",
        east.openable_area_m2
    );
}

/// A zero-depth overhang does not set the EnergyPlus window geometry, but its
/// distances still define the natural-ventilation aperture and its provenance.
#[test]
fn zero_depth_overhang_retains_natural_ventilation_aperture() {
    let xml = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let overhang = "<Overhangs><Depth>0.0</Depth>\
                    <DistanceToTopOfWindow>1.0</DistanceToTopOfWindow>\
                    <DistanceToBottomOfWindow>4.0</DistanceToBottomOfWindow></Overhangs>";
    let edited = xml.replacen(
        "<AttachedToWall idref='Wall1'/>\n          </Window>",
        &format!("<AttachedToWall idref='Wall1'/>{overhang}\n          </Window>"),
        1,
    );
    assert_ne!(edited, xml, "the first window gains a zero-depth overhang");
    let (_dir, hpxml_path) = write_hpxml(&edited);
    let dwelling = Dwelling::from_config(config(&hpxml_path)).expect("the dwelling builds");
    assert_natural_ventilation_mirrors_solver(&dwelling);

    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the windows remain operable");
    let north = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 0.0)
        .expect("the zero-depth overhang window produces an aperture");
    assert_eq!(north.height_source, WindowHeightSource::Overhang);
    assert!((north.height_m - 3.0 * 0.3048).abs() < 1e-12);
}

/// A declared operable fraction, rather than the 0.67 default, determines
/// that window's openable area without changing the other windows.
#[test]
fn resolved_model_uses_each_windows_declared_operable_fraction() {
    let xml = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let edited = xml.replacen(
        "<FractionOperable>0.67</FractionOperable>",
        "<FractionOperable>0.25</FractionOperable>",
        1,
    );
    assert_ne!(edited, xml, "the first window's operable fraction changes");
    let (_dir, hpxml_path) = write_hpxml(&edited);
    let dwelling = Dwelling::from_config(config(&hpxml_path)).expect("the edited dwelling builds");
    assert_natural_ventilation_mirrors_solver(&dwelling);

    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the other windows remain operable");
    assert_eq!(nv.openings.len(), 4);
    let north = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 0.0)
        .expect("the edited north window produced an aperture");
    let expected_north = 108.0 * 0.092_903_04 * 0.25 * 0.5;
    assert!(
        (north.openable_area_m2 - expected_north).abs() < 1e-12,
        "the declared 0.25 fraction sets the north aperture's area"
    );
    let east = nv
        .openings
        .iter()
        .find(|opening| opening.azimuth_deg == 90.0)
        .expect("the unedited east window produced an aperture");
    let expected_east = 72.0 * 0.092_903_04 * 0.67 * 0.5;
    assert!(
        (east.openable_area_m2 - expected_east).abs() < 1e-12,
        "the unedited east window keeps the default operable fraction"
    );
}

/// A multi-storey HPXML dwelling reports each window's overhang-derived
/// aperture height and gross-wall side ratio, split evenly across the storey
/// bands with each band's sill centred in its storey.
#[test]
fn resolved_model_reports_multi_storey_natural_ventilation() {
    let dir = fixture_dir("resstock/2025.1/bldg0000022");
    let dwelling = dwelling_from_fixture(
        &dir.join("home.xml"),
        &dir.join("in.schedules.csv"),
        &fixture_dir("resstock/2025.1/weather/G1500030_2018.csv"),
    );
    assert_natural_ventilation_mirrors_solver(&dwelling);

    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the fixture declares operable windows");
    assert_eq!(nv.openings.len(), 20, "10 windows split across 2 storeys");

    // The overhang distances and the gross exterior wall geometry are both
    // recorded as their own provenance, never as a resolved default.
    for opening in &nv.openings {
        assert_eq!(opening.height_source, WindowHeightSource::Overhang);
        assert_eq!(opening.side_ratio_source, SideRatioSource::GrossWallArea);
    }
    for expected_ft in [3.5, 3.1, 3.3] {
        assert!(
            nv.openings
                .iter()
                .any(|opening| (opening.height_m - expected_ft * 0.3048).abs() < 1e-9),
            "a {expected_ft} ft overhang aperture must be present"
        );
    }

    // Group the apertures by their window identity: for two storeys each
    // window emits two bands with identical geometry and half its openable
    // area, one ceiling-plus-rim above the other. Two windows may share a
    // geometry, so a group holds a whole number of two-band pairs.
    let mut bands: std::collections::BTreeMap<(u64, u64, u64, u64), Vec<f64>> =
        std::collections::BTreeMap::new();
    for opening in &nv.openings {
        bands
            .entry((
                opening.azimuth_deg.to_bits(),
                opening.height_m.to_bits(),
                opening.side_ratio.to_bits(),
                opening.openable_area_m2.to_bits(),
            ))
            .or_default()
            .push(opening.z_bot_m);
    }
    assert!(!bands.is_empty());
    let mut step_m: Option<f64> = None;
    for ((_, height_bits, _, _), sills) in &bands {
        assert_eq!(
            sills.len() % 2,
            0,
            "each window contributes one band per storey"
        );
        let height_m = f64::from_bits(*height_bits);
        let lower = sills.iter().copied().fold(f64::INFINITY, f64::min);
        let upper = sills.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let lower_count = sills
            .iter()
            .filter(|sill| (**sill - lower).abs() < 1e-9)
            .count();
        let upper_count = sills
            .iter()
            .filter(|sill| (**sill - upper).abs() < 1e-9)
            .count();
        assert_eq!(
            lower_count, upper_count,
            "a window's bands each carry half its openable area"
        );
        assert_eq!(lower_count + upper_count, sills.len());

        let this_step = upper - lower;
        match step_m {
            Some(previous) => assert!(
                (previous - this_step).abs() < 1e-9,
                "every band pair shares the storey-plus-rim spacing"
            ),
            None => step_m = Some(this_step),
        }
        let ceiling_m = this_step - 0.1524;
        assert!(
            (lower - (ceiling_m - height_m) / 2.0).abs() < 1e-9,
            "the lower band's sill is centred in the first storey"
        );
    }
}

/// A dwelling whose windows declare no operable fraction reports `None` for
/// its resolved natural ventilation rather than an empty configuration.
#[test]
fn resolved_model_reports_no_natural_ventilation_without_operable_windows() {
    let xml = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let closed = xml.replace(
        "<FractionOperable>0.67</FractionOperable>",
        "<FractionOperable>0.0</FractionOperable>",
    );
    assert_ne!(closed, xml, "the operable fraction anchor must match");
    let (_dir, hpxml_path) = write_hpxml(&closed);

    let dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("the window-closed dwelling builds");
    assert_eq!(
        dwelling.resolved_model().natural_ventilation,
        None,
        "a dwelling with no operable windows reports no natural ventilation"
    );
    assert!(
        dwelling
            .thermal_solver()
            .config()
            .natural_ventilation
            .is_empty(),
        "the solver assembles no natural-ventilation config either"
    );
}

/// An active natural-ventilation mode on a dwelling with no operable window
/// area fails closed at assembly, while an explicit `no_vent` override still
/// reports a distinct entry (so `NoVent` is distinguishable from `None`).
#[test]
fn natural_ventilation_override_without_operable_windows() {
    let xml = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let closed = xml.replace(
        "<FractionOperable>0.67</FractionOperable>",
        "<FractionOperable>0.0</FractionOperable>",
    );
    let (_dir, hpxml_path) = write_hpxml(&closed);

    let mut active = config(&hpxml_path);
    active.settings.overrides = Some(serde_json::json!({
        "natural_ventilation": {"mode": "forced_open"}
    }));
    let Err(err) = Dwelling::from_config(active) else {
        panic!("an active mode without operable window area must fail closed");
    };
    assert!(
        err.to_string().contains("operable window area"),
        "the error names the missing area: {err}"
    );

    let mut no_vent = config(&hpxml_path);
    no_vent.settings.overrides = Some(serde_json::json!({
        "natural_ventilation": {"mode": "no_vent"}
    }));
    let mut dwelling = Dwelling::from_config(no_vent).expect("the no_vent override builds");
    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("no_vent reports a distinct entry");
    assert_eq!(nv.mode, hares_input::NaturalVentilationMode::NoVent);
    assert!(
        nv.openings.is_empty(),
        "the windowless dwelling has no apertures"
    );
    dwelling
        .step()
        .expect("the aperture-free no_vent dwelling steps");
    assert_eq!(
        dwelling
            .thermal_solver()
            .component_gains()
            .natural_vent_m3_s,
        0.0,
        "the empty AFN model remains disabled at runtime"
    );
}

/// A four-facade dwelling whose exterior walls declare their azimuths reports
/// the exact gross-area side ratios the pressure coefficient reads.
#[test]
fn resolved_model_reports_gross_wall_side_ratios() {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    let dwelling = dwelling_from_fixture(
        &dir.join("building.xml"),
        &dir.join("schedule.csv"),
        &canonical_weather(),
    );
    assert_natural_ventilation_mirrors_solver(&dwelling);

    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("the fixture declares operable windows");
    assert!(!nv.openings.is_empty());
    for opening in &nv.openings {
        // This fixture declares 4 ft overhang geometry. Its height equals the
        // default numerically, but its provenance remains the declaration.
        assert_eq!(opening.height_source, WindowHeightSource::Overhang);
        assert!((opening.height_m - 1.2192).abs() < 1e-12);
        let expected = match opening.azimuth_deg as i64 {
            0 | 180 => 4.0 / 3.0,
            90 | 270 => 0.75,
            other => panic!("unexpected facade azimuth {other}"),
        };
        assert_eq!(opening.side_ratio_source, SideRatioSource::GrossWallArea);
        assert!(
            (opening.side_ratio - expected).abs() < 1e-12,
            "azimuth {}: side ratio {} must be the gross ratio {expected}",
            opening.azimuth_deg,
            opening.side_ratio
        );
    }
}

/// A synthetic TOML dwelling reports `WindowHeightSource::Configured`
/// (`"configured"`) for windows that set `height_m` explicitly, and
/// `WindowHeightSource::Default` (`"default"`) for windows that omit it,
/// rather than mislabeling synthetic heights as overhang-derived.
#[test]
fn synthetic_window_height_provenance_distinguishes_configured_from_default() {
    let toml = r#"
building_id = 1

[simulation]
start_time = "2023-07-01T00:00:00Z"
duration = 3600
time_res = 3600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 100.0
zone_volume_m3 = 250.0

[materials]
wall_r_value_m2_k_w = 2.5

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0

[setpoints]
heating_c = 20.0
cooling_c = 25.0

[infiltration]
ach = 0.3

[[windows]]
id = "win-configured"
area_m2 = 3.0
azimuth_deg = 180.0
u_factor_w_m2_k = 2.0
shgc = 0.4
fraction_operable = 0.67
attached_to_wall_id = "wall-south"
height_m = 1.0

[[windows]]
id = "win-default"
area_m2 = 3.0
azimuth_deg = 0.0
u_factor_w_m2_k = 2.0
shgc = 0.4
fraction_operable = 0.67
attached_to_wall_id = "wall-north"

[weather]
outdoor_temp_c = 15.0
"#;
    let dir = tempfile::tempdir().expect("tempdir creates");
    let toml_path = dir.path().join("synthetic_windows.toml");
    std::fs::write(&toml_path, toml).expect("synthetic TOML writes");
    let dwelling = Dwelling::from_toml_config(&toml_path).expect("synthetic dwelling builds");
    assert_natural_ventilation_mirrors_solver(&dwelling);

    let nv = dwelling
        .resolved_model()
        .natural_ventilation
        .as_ref()
        .expect("synthetic dwelling declares operable windows");
    assert_eq!(nv.openings.len(), 2);

    let south = nv
        .openings
        .iter()
        .find(|o| (o.azimuth_deg - 180.0).abs() < 1e-9)
        .expect("south configured opening present");
    assert!((south.height_m - 1.0).abs() < 1e-12);
    assert_eq!(south.height_source, WindowHeightSource::Configured);
    assert_eq!(south.height_source.label(), "configured");

    let north = nv
        .openings
        .iter()
        .find(|o| o.azimuth_deg.abs() < 1e-9)
        .expect("north default opening present");
    assert!((north.height_m - 1.2192).abs() < 1e-12);
    assert_eq!(north.height_source, WindowHeightSource::Default);
    assert_eq!(north.height_source.label(), "default");
}

// ---------------------------------------------------------------------------
// HPXML heat pump water heater assembly
// ---------------------------------------------------------------------------

/// The ResStock fixture's own HPXML, schedule and weather, at the site's
/// resolved standard-time offset and the weather file's own year.
fn resstock_config(building: &str, weather_station: &str) -> DwellingConfig {
    let home = project_root()
        .join("tests/fixtures/resstock/2025.1")
        .join(building);
    let mut config = config(&home.join("home.xml"));
    config.schedule = Some(InputSource::Path(home.join("in.schedules.csv")));
    config.weather = WeatherInput::Path(
        project_root()
            .join("tests/fixtures/resstock/2025.1/weather")
            .join(format!("{weather_station}_2018.csv")),
    );
    config.settings.sim_config.weather_year = hares_input::WeatherYear::Actual;
    let offset = hares_core::dwelling::site_offset(&config).expect("the site offset resolves");
    config.settings.sim_config.start_time = offset
        .with_ymd_and_hms(2018, 1, 1, 0, 0, 0)
        .single()
        .expect("the local start resolves");
    config
}

fn resstock_hpwh_config() -> DwellingConfig {
    resstock_config("bldg0019694", "G5300330")
}

/// The heat pump water heater's resolved typed config from the production
/// resolver (`Dwelling::from_config`'s own resolution step).
fn resolved_hpwh_config(hpxml: &Path) -> hares_equipment::HeatPumpWaterHeaterConfig {
    let building = hares_input::hpxml::parse_hpxml(hpxml).expect("the HPXML parses");
    let specs = hares_input::hpxml::equipment::resolve_equipment(
        &building,
        building.climate_zone_iecc.as_deref(),
        None,
        &hares_input::defaults::DefaultsStore::empty(),
        None,
        &mut Vec::new(),
    )
    .expect("the equipment resolves");
    specs
        .iter()
        .find(|spec| spec.name == "Heat Pump Water Heater")
        .expect("the dwelling has a heat pump water heater")
        .typed_config
        .as_ref()
        .expect("the heat pump water heater carries a typed config")
        .typed()
        .expect("the heat pump water heater typed config")
}

/// The ResStock HPWH declares its compressor thermal output and its backup
/// element capacity in the HPXML-native Btu/h and a hybrid operating mode;
/// the production resolver maps all three onto their true fields, and the
/// assembled dwelling carries the compressor capacity and the declared tank
/// volume through to the equipment model and steps.
#[test]
fn resstock_hpwh_capacities_reach_the_assembled_dwelling() {
    let home = project_root().join("tests/fixtures/resstock/2025.1/bldg0019694/home.xml");
    let config = resolved_hpwh_config(&home);
    // 6273 Btu/h of compressor thermal output, 15355 Btu/h of backup element
    // capacity, and a hybrid/auto operating mode.
    assert!(
        (config.compressor_power_w.expect("compressor capacity") - 1838.4348).abs() < 1e-3,
        "the compressor thermal output must map to the compressor field, got {:?}",
        config.compressor_power_w
    );
    assert!(
        (config.backup_element_power_w.expect("backup capacity") - 4500.1063).abs() < 1e-3,
        "the backup element capacity must map to the backup field, got {:?}",
        config.backup_element_power_w
    );
    assert_eq!(
        config.hp_only_mode,
        Some(false),
        "hybrid/auto must resolve to the hybrid control strategy"
    );

    let mut dwelling =
        Dwelling::from_config(resstock_hpwh_config()).expect("the resstock HPWH dwelling builds");
    let (compressor_w, volume_m3) = {
        let model = dwelling.resolved_model();
        (
            parameter(model, "Heat Pump Water Heater", "heating_capacity_w").value,
            parameter(model, "Heat Pump Water Heater", "tank_volume_m3").value,
        )
    };
    assert!(
        (compressor_w - 1838.4348).abs() < 1e-3,
        "the assembled compressor must carry the resolved thermal capacity, got {compressor_w} W"
    );
    let expected_volume_m3 = 50.0 * 0.9 * 0.003_785_411_784;
    assert!(
        (volume_m3 - expected_volume_m3).abs() < 1e-6,
        "the declared 50 gal tank must be preserved, got {volume_m3} m3"
    );

    let step_result = dwelling.step().expect("the assembled dwelling steps");
    assert!(step_result.net_electric_power_w.is_finite());
}

/// The cz4a fixture with its heat pump water heater moved to the given
/// location and UEF, plus the given extra water-heating-system elements.
/// Returns the temp directory, the HPXML path, and the built dwelling.
fn lockout_hpwh_dwelling(
    location: &str,
    uniform_energy_factor: f64,
    extra_elements: &str,
    duration: Duration,
) -> (tempfile::TempDir, PathBuf, Dwelling) {
    let dir = fixture_dir("parity/cz4a_ashp_hpwh");
    let xml = std::fs::read_to_string(dir.join("building.xml")).expect("the fixture HPXML reads");
    for anchor in [
        "<Location dataSource='software'>living space</Location>",
        "<UniformEnergyFactor>3.75</UniformEnergyFactor>",
        "<FirstHourRating>68.0</FirstHourRating>",
    ] {
        assert!(xml.contains(anchor), "missing HPXML anchor: {anchor}");
    }
    let edited = xml
        .replace(
            "<Location dataSource='software'>living space</Location>",
            &format!("<Location>{location}</Location>"),
        )
        .replace(
            "<UniformEnergyFactor>3.75</UniformEnergyFactor>",
            &format!("<UniformEnergyFactor>{uniform_energy_factor}</UniformEnergyFactor>"),
        )
        .replace(
            "<FirstHourRating>68.0</FirstHourRating>",
            &format!("<FirstHourRating>68.0</FirstHourRating>{extra_elements}"),
        );
    let (tmp, hpxml_path) = write_hpxml(&edited);

    let mut config = config(&hpxml_path);
    config.schedule = Some(InputSource::Path(dir.join("schedule.csv")));
    config.weather = WeatherInput::Path(canonical_weather());
    config.settings.sim_config.start_time =
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start parses");
    config.settings.sim_config.duration = duration;
    let dwelling = Dwelling::from_config(config).expect("the lockout HPWH dwelling builds");
    (tmp, hpxml_path, dwelling)
}

/// The index of the dwelling's heat pump water heater in its equipment list.
fn hpwh_index(dwelling: &Dwelling) -> usize {
    dwelling
        .equipment()
        .iter()
        .position(|e| e.descriptor().equipment_type.as_ref() == "Heat Pump Water Heater")
        .expect("the dwelling has a heat pump water heater")
}

/// Drive a backup-less heat-pump-only unit through a cold call during its
/// ambient lockout and prove that neither a backup mode nor backup power
/// appears through the full dwelling assembly.
fn assert_backup_less_heat_pump_only_never_dispatches_backup(
    location: &str,
    uniform_energy_factor: f64,
    ambient_is_locked_out: impl Fn(&Dwelling) -> bool,
) {
    use hares_types::OperatingMode;
    use hares_types::telemetry_keys as tk;

    let (_tmp, hpxml_path, mut dwelling) = lockout_hpwh_dwelling(
        location,
        uniform_energy_factor,
        "<BackupHeatingCapacity>0</BackupHeatingCapacity>\
         <HPWHOperatingMode>heat pump only</HPWHOperatingMode>",
        Duration::hours(24),
    );
    let index = hpwh_index(&dwelling);

    let config = resolved_hpwh_config(&hpxml_path);
    assert_eq!(
        config.backup_element_power_w,
        Some(0.0),
        "an explicit zero backup capacity must survive the resolution"
    );
    assert_eq!(
        config.hp_only_mode,
        Some(true),
        "heat pump only must survive the resolution"
    );
    let setpoint_c = parameter(
        dwelling.resolved_model(),
        "Heat Pump Water Heater",
        "setpoint_c",
    )
    .value;

    let mut coldest_lockout_tank_c = f64::INFINITY;
    for _ in 0..96 {
        dwelling.step().expect("the dwelling steps");
        let hpwh = &dwelling.equipment()[index];
        let mode = hpwh.core_output().state.operating_mode;
        assert!(
            !matches!(
                mode,
                Some(OperatingMode::BackupElement | OperatingMode::Standby)
            ),
            "a unit with no backup element must never dispatch one, got {mode:?}"
        );
        let element_w = hpwh
            .telemetry()
            .get(tk::BACKUP_ELEMENT_POWER_W)
            .expect("the unit reports its element power");
        assert_eq!(element_w, 0.0, "the backup element must draw no power");
        let tank_c = hpwh
            .telemetry()
            .get(tk::TANK_AVG_TEMP_C)
            .expect("the unit reports its tank temperature");
        if ambient_is_locked_out(&dwelling) {
            coldest_lockout_tank_c = coldest_lockout_tank_c.min(tank_c);
        }
    }

    // The guard is only exercised when the tank calls for heat during the
    // lockout, not while the unit is idle or the compressor is available.
    assert!(
        coldest_lockout_tank_c < setpoint_c - 13.0,
        "the run must draw the tank below the backup threshold during lockout: coldest \
         {coldest_lockout_tank_c} C, setpoint {setpoint_c} C"
    );
}

/// The standard compressor class is locked out by the 4.44 C
/// `other non-freezing space` ambient floor, and its absent backup element
/// stays off through a cold call.
#[test]
fn backup_less_heat_pump_only_never_enters_backup_element_mode() {
    assert_backup_less_heat_pump_only_never_dispatches_backup(
        "other non-freezing space",
        3.75,
        |dwelling| {
            dwelling
                .latest_env()
                .ambient_air(hares_types::AmbientLocation::OtherNonFreezingSpace)
                .expect("the non-freezing ambient is computed")
                .dry_bulb_c
                < (45.0_f64 - 32.0) * 5.0 / 9.0
        },
    );
}

/// A low-power 120 V unit remains available at 4.44 C, so its lockout case
/// uses the cold outdoor ambient below its own 2.78 C floor. Its absent
/// backup element stays off through a cold call in that regime too.
#[test]
fn backup_less_low_power_unit_never_enters_backup_element_mode_during_lockout() {
    assert_backup_less_heat_pump_only_never_dispatches_backup("outside", 4.9, |dwelling| {
        dwelling.latest_env().weather.outdoor_temp_c < (37.0_f64 - 32.0) * 5.0 / 9.0
    });
}

/// An omitted backup element keeps the equipment model's 4500 W default
/// through the full assembly: under ambient lockout the compressor is locked
/// out and the default element is the only heat source, so it fires once the
/// tank calls for heat.
#[test]
fn omitted_backup_element_defaults_to_4500_w_and_fires_on_lockout() {
    use hares_types::telemetry_keys as tk;

    let (_, _, mut dwelling) =
        lockout_hpwh_dwelling("other non-freezing space", 3.75, "", Duration::hours(24));
    let index = hpwh_index(&dwelling);

    let mut peak_element_w = 0.0_f64;
    for _ in 0..96 {
        dwelling.step().expect("the dwelling steps");
        let element_w = dwelling.equipment()[index]
            .telemetry()
            .get(tk::BACKUP_ELEMENT_POWER_W)
            .expect("the unit reports its element power");
        peak_element_w = peak_element_w.max(element_w);
    }
    assert!(
        (peak_element_w - 4500.0).abs() < 1.0,
        "an omitted backup element must default to 4500 W and fire under lockout, peak \
         {peak_element_w} W"
    );
}

/// The resolved window read-back carries each window's effective geometric
/// overhang: the SI geometry and its sky-dome factor on a shaded window, and
/// `None` on a window with no `<Overhangs>`.
#[test]
fn resolved_model_reports_each_windows_geometric_overhang() {
    let shaded = Dwelling::from_config(cz4a_config()).expect("the overhung dwelling builds");
    let model = shaded.resolved_model();
    assert!(
        !model.windows.is_empty(),
        "the fixture must declare windows, or the read-back is vacuous"
    );
    let mut shaded_windows = 0;
    for window in &model.windows {
        let Some(overhang) = window.overhang else {
            continue;
        };
        shaded_windows += 1;
        assert!(overhang.depth_m > 0.0, "{}: depth is positive", window.id);
        assert!(overhang.top_offset_m >= 0.0, "{}: top offset", window.id);
        assert!(overhang.height_m > 0.0, "{}: height is positive", window.id);
        assert!(
            overhang.sky_dome_factor > 0.0 && overhang.sky_dome_factor <= 1.0,
            "{}: sky-dome factor {} is a view factor in (0, 1]",
            window.id,
            overhang.sky_dome_factor
        );
        let recomputed =
            OverhangGeometry::new(overhang.depth_m, overhang.top_offset_m, overhang.height_m)
                .expect("the read-back geometry is valid")
                .sky_dome_factor();
        assert_eq!(
            overhang.sky_dome_factor.to_bits(),
            recomputed.to_bits(),
            "{}: the read-back's sky-dome factor must derive from its own geometry",
            window.id
        );
    }
    assert_eq!(
        shaded_windows, 6,
        "the fixture declares six overhung windows"
    );

    let thermal_config = shaded.thermal_solver().config();
    let mut shaded_lwr_windows = 0;
    for (&surface_id, properties) in &thermal_config.window_properties {
        let exterior = thermal_config
            .exterior_surfaces
            .iter()
            .find(|surface| surface.surface_id == surface_id)
            .unwrap_or_else(|| panic!("window {surface_id} has an exterior LWR surface"));
        let expected = properties
            .overhang
            .map_or(1.0, OverhangGeometry::sky_dome_factor);
        assert_eq!(
            exterior.sky_dome_factor.to_bits(),
            expected.to_bits(),
            "window {surface_id}: the real builder wires its overhang into exterior LWR"
        );
        if properties.overhang.is_some() {
            shaded_lwr_windows += 1;
        }
    }
    assert_eq!(
        shaded_lwr_windows, 6,
        "the LWR wiring check covers every overhung window"
    );

    let unshaded =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    let unshaded_model = unshaded.resolved_model();
    assert!(
        !unshaded_model.windows.is_empty(),
        "the base fixture must declare windows"
    );
    assert!(
        unshaded_model
            .windows
            .iter()
            .all(|window| window.overhang.is_none()),
        "a window with no <Overhangs> reports no overhang"
    );
}

/// The read-back records every configured doorway's resolved sizing open
/// fraction: a closeable interior door defaults to `0.0` (room isolation), a
/// permanent archway keeps its declared fraction, and an explicit
/// `sizing_open_fraction` overrides both.
#[test]
fn resolved_model_reports_every_doorway_sizing_open_fraction() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("doorway_sizing.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 36.0
volume_m3 = 97.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 27.0

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Bedroom"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[zones]]
key = "hall"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Hall"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[zones]]
key = "den"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Den"
floor_area_m2 = 12.0
volume_m3 = 32.4

[[doorways]]
connection_id = "closeable-bedroom-door"
zone_a = "living"
zone_b = "bedroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[doorways]]
connection_id = "permanent-hall-arch"
zone_a = "living"
zone_b = "hall"
width_m = 1.2
height_m = 2.1
open_fraction = 0.4
permanent_opening = true

[[doorways]]
connection_id = "override-den-arch"
zone_a = "living"
zone_b = "den"
width_m = 1.2
height_m = 2.1
open_fraction = 0.9
permanent_opening = true
sizing_open_fraction = 0.25

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.4

[[occupancy]]
zone_key = "bedroom"
share = 0.2

[[occupancy]]
zone_key = "hall"
share = 0.2

[[occupancy]]
zone_key = "den"
share = 0.2

[simulation]
start_time = "2024-01-01T00:00:00-07:00"
duration = 3600
time_res = 3600
master_seed = 0

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 72.0
zone_volume_m3 = 194.4

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 27.0

[infiltration]
ach = 0.5
"#,
    )
    .expect("write doorway sizing fixture");

    let dwelling = Dwelling::from_toml_config(&path).expect("the synthetic dwelling builds");
    let building = dwelling.blueprint().inputs().hpxml.building();
    let zone_id_for = |key: &str| {
        let key = hares_types::ZoneKey::from(key);
        building
            .zone_index_by_key(&key)
            .map(|index| u16::try_from(index + 1).expect("zone id fits"))
            .expect("declared zone exists")
    };
    let doorways: Vec<_> = dwelling
        .resolved_model()
        .doorways
        .iter()
        .map(|doorway| {
            (
                doorway.connection_id.as_str(),
                doorway.zone_a.0,
                doorway.zone_b.0,
                doorway.sizing_open_fraction,
            )
        })
        .collect();
    assert_eq!(
        doorways,
        vec![
            (
                "closeable-bedroom-door",
                zone_id_for("living"),
                zone_id_for("bedroom"),
                0.0,
            ),
            (
                "permanent-hall-arch",
                zone_id_for("living"),
                zone_id_for("hall"),
                0.4,
            ),
            (
                "override-den-arch",
                zone_id_for("living"),
                zone_id_for("den"),
                0.25,
            ),
        ]
    );
}

// ---------------------------------------------------------------------------
// Zone metadata read-back
// ---------------------------------------------------------------------------

/// The zone signature the zone-metadata tests assert: the zone id, canonical
/// name, type and conditioned flag, in the read-back's own order.
fn zone_signature(model: &hares_core::ResolvedModel) -> Vec<(u16, String, ZoneType, bool)> {
    model
        .zones
        .iter()
        .map(|zone| {
            (
                zone.id.0,
                zone.name.clone(),
                zone.zone_type.clone(),
                zone.is_conditioned,
            )
        })
        .collect()
}

/// A single-zone dwelling reports one conditioned zone: the canonical
/// "Indoor" name, the conditioned type and flag, and the assembled volume and
/// declared floor area.
#[test]
fn single_zone_dwelling_reports_one_conditioned_zone() {
    let dwelling = Dwelling::from_config(config(&fixture("base-bldgtype-multifamily.xml")))
        .expect("the single-zone dwelling builds");
    let model = dwelling.resolved_model();
    assert_eq!(
        zone_signature(model),
        vec![(1, "Indoor".to_string(), ZoneType::Conditioned, true)]
    );
    let zone = &model.zones[0];
    assert!(
        zone.volume_m3 > 0.0,
        "the conditioned zone carries a positive volume"
    );
    assert!(
        zone.floor_area_m2.is_some_and(|area| area > 0.0),
        "the conditioned zone declares a positive floor area"
    );
}

/// A multi-zone dwelling reports its zones sorted by ascending id, named
/// canonically, typed and conditioned-flagged, identically from
/// `resolved_model()`, `DwellingBlueprint::validate()` and the telemetry
/// snapshot's aligned vectors. The unconditioned attic and garage are flagged
/// unconditioned; the conditioned basement merged into the conditioned zone
/// and reports no zone of its own.
#[test]
fn multi_zone_metadata_matches_across_resolved_model_validate_and_telemetry() {
    let cfg = config(&fixture("base-foundation-basement-garage.xml"));
    let blueprint = DwellingBlueprint::from_config(cfg.clone()).expect("the blueprint builds");
    let validated = blueprint.validate().expect("the blueprint validates");
    let dwelling = Dwelling::from_config(cfg).expect("the dwelling builds");
    let model = dwelling.resolved_model();

    let expected = vec![
        (1u16, "Indoor".to_string(), ZoneType::Conditioned, true),
        (2, "Zone2".to_string(), ZoneType::Attic, false),
        (3, "Zone3".to_string(), ZoneType::Garage, false),
    ];
    assert_eq!(zone_signature(model), expected);
    assert_eq!(
        zone_signature(&validated),
        expected,
        "validate() reports the same zones as the built dwelling"
    );
    assert_eq!(
        validated.zones, model.zones,
        "validate() and resolved_model() report identical zone metadata"
    );

    let telemetry = dwelling.telemetry().expect("the telemetry snapshot builds");
    assert_eq!(
        telemetry.zone_ids,
        model.zones.iter().map(|zone| zone.id).collect::<Vec<_>>(),
        "telemetry zone ids align with resolved_model().zones"
    );
    assert_eq!(
        telemetry.zone_names,
        model
            .zones
            .iter()
            .map(|zone| zone.name.clone())
            .collect::<Vec<_>>(),
        "telemetry zone names align with resolved_model().zones"
    );
    assert_eq!(
        telemetry.zone_types,
        model
            .zones
            .iter()
            .map(|zone| zone.zone_type.clone())
            .collect::<Vec<_>>(),
        "telemetry zone types align with resolved_model().zones"
    );
    assert_eq!(
        telemetry.zone_is_conditioned,
        model
            .zones
            .iter()
            .map(|zone| zone.is_conditioned)
            .collect::<Vec<_>>(),
        "telemetry conditioned flags align with resolved_model().zones"
    );
    assert_eq!(telemetry.zone_temperatures_c.len(), model.zones.len());
    assert_eq!(telemetry.setpoint_heat_c.len(), model.zones.len());
    assert_eq!(telemetry.setpoint_cool_c.len(), model.zones.len());

    let building = dwelling.blueprint().inputs().hpxml.building();
    for (idx, zone) in model.zones.iter().enumerate() {
        let live = dwelling
            .latest_env()
            .zones
            .iter()
            .find(|live| live.id == zone.id)
            .expect("every resolved zone has live state");
        assert_eq!(
            zone.volume_m3.to_bits(),
            live.volume_m3.to_bits(),
            "zone {} reports its own assembled volume",
            zone.id.0
        );
        assert_eq!(
            zone.floor_area_m2, building.zones[idx].floor_area_m2,
            "zone {} reports its own declared floor area",
            zone.id.0
        );
        assert_eq!(
            telemetry.zone_temperatures_c[idx].to_bits(),
            live.temperature_c.to_bits(),
            "telemetry temperature {} aligns with the same zone id",
            zone.id.0
        );
    }
}

/// A conditioned garage merges into the conditioned zone: the fixture's
/// garage surfaces name conditioned space, so no Garage zone appears and the
/// merged space is conditioned.
#[test]
fn a_conditioned_garage_reports_no_garage_zone() {
    let xml = std::fs::read_to_string(fixture("base-foundation-basement-garage.xml"))
        .expect("the fixture reads");
    let xml = xml
        .replace(
            "<InteriorAdjacentTo>garage</InteriorAdjacentTo>",
            "<InteriorAdjacentTo>garage - conditioned</InteriorAdjacentTo>",
        )
        .replace(
            "<ExteriorAdjacentTo>garage</ExteriorAdjacentTo>",
            "<ExteriorAdjacentTo>garage - conditioned</ExteriorAdjacentTo>",
        );
    let (_dir, path) = write_hpxml(&xml);
    let dwelling = Dwelling::from_config(config(&path)).expect("the dwelling builds");
    let zones = &dwelling.resolved_model().zones;
    assert!(
        zones
            .iter()
            .all(|zone| zone.zone_type != hares_input::hpxml::ZoneType::Garage),
        "a conditioned garage merges into the conditioned zone, got {zones:?}"
    );
    assert!(zones.iter().any(|zone| zone.is_conditioned));
}

/// A conditioned attic merges into the conditioned zone: the attic
/// declaration and its surfaces name conditioned space, so the dwelling
/// reports one conditioned zone and no Attic.
#[test]
fn a_conditioned_attic_reports_no_attic_zone() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("the fixture reads");
    let xml = base
        .replace(
            "<Attic>\n                <Vented>false</Vented>\n              </Attic>",
            "<Attic><Conditioned>true</Conditioned></Attic>",
        )
        .replace("attic - unvented", "conditioned space");
    let (_dir, path) = write_hpxml(&xml);
    let dwelling = Dwelling::from_config(config(&path)).expect("the dwelling builds");
    let zones = &dwelling.resolved_model().zones;
    assert_eq!(
        zones.len(),
        1,
        "a conditioned attic merges into the conditioned zone, got {zones:?}"
    );
    assert!(zones[0].zone_type == ZoneType::Conditioned && zones[0].is_conditioned);
}

/// An unconditioned foundation reports its own Foundation zone, flagged
/// unconditioned, alongside the dwelling's unconditioned attic.
#[test]
fn an_unconditioned_foundation_reports_an_unconditioned_zone() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("the fixture reads");
    let xml = base
        .replace(
            "<Basement>\n                <Conditioned>true</Conditioned>\n              </Basement>",
            "<Crawlspace><Vented>true</Vented></Crawlspace>",
        )
        .replace("basement - conditioned", "crawlspace - vented");
    let (_dir, path) = write_hpxml(&xml);
    let dwelling = Dwelling::from_config(config(&path)).expect("the dwelling builds");
    let zones = &dwelling.resolved_model().zones;
    let foundation = zones
        .iter()
        .find(|zone| zone.zone_type == hares_input::hpxml::ZoneType::Foundation)
        .expect("an unconditioned crawlspace reports a Foundation zone");
    assert!(
        !foundation.is_conditioned,
        "an unconditioned foundation is flagged unconditioned"
    );
    assert!(
        zones.iter().any(|zone| {
            zone.zone_type == hares_input::hpxml::ZoneType::Attic && !zone.is_conditioned
        }),
        "the unconditioned attic is flagged unconditioned, got {zones:?}"
    );
}

/// The resolved model carries the dwelling's live electrical service and
/// stays in lockstep with the dwelling accessor through a mid-run upgrade.
#[test]
fn resolved_model_electrical_service_tracks_live_service_updates() {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    let panels = "<ElectricPanels><ElectricPanel>\
        <SystemIdentifier id='ElectricPanel1'/>\
        <Voltage>240</Voltage>\
        <MaxCurrentRating>150.0</MaxCurrentRating>\
        </ElectricPanel></ElectricPanels>";
    let edited = base.replacen("</Systems>", &format!("{panels}\n      </Systems>"), 1);
    assert_ne!(base, edited, "base.xml carries the </Systems> anchor");
    let (_dir, hpxml_path) = write_hpxml(&edited);

    let mut dwelling =
        Dwelling::from_config(config(&hpxml_path)).expect("the panel-rated dwelling builds");
    let initial = hares_types::ElectricalService {
        main_breaker_a: Some(150),
        ..hares_types::ElectricalService::north_america_split_phase()
    };
    assert_eq!(dwelling.electrical_service(), initial);
    assert_eq!(dwelling.resolved_model().electrical_service, initial);

    dwelling
        .upgrade_panel(200, Some(225))
        .expect("the upgrade applies");
    let upgraded = dwelling.electrical_service();
    assert_eq!(upgraded.main_breaker_a, Some(200));
    assert_eq!(upgraded.busbar_rating_a, Some(225));
    assert_eq!(dwelling.resolved_model().electrical_service, upgraded);
}

/// The resolved entry for `name` from the dwelling's read-back.
fn resolved_entry<'a>(
    dwelling: &'a Dwelling,
    name: &str,
) -> &'a hares_core::resolved::ResolvedEquipment {
    dwelling
        .resolved_model()
        .equipment
        .iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("resolved equipment '{name}' not found"))
}

fn replacement_equipment_snapshot(
    dwelling: &Dwelling,
    name: &str,
) -> Option<hares_core::resolved::ResolvedDer1547> {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .and_then(|eq| eq.resolved_der())
}

/// The DER read-back is populated at assembly (live rating, resolved
/// grid-code profile and priority, and the resolved curves), and stays
/// `None` for non-DER equipment. Live updates preserve assembly-time
/// parameters; equipment replacement rebuilds the whole entry.
#[test]
fn resolved_model_der_metadata_refreshes_across_update_and_replace() {
    let profile = common::der_voltage_profile(0.0);
    let mut dwelling =
        common::build_multi_der_dwelling("2023-06-01T12:00:00-07:00", 3600, 900, &profile);
    let names = multi_der_names(&dwelling);
    let der_names = [&names.0, &names.1, &names.2];

    for (name, expected_va) in [(&names.0, 5000.0), (&names.1, 7000.0), (&names.2, 6500.0)] {
        let equipment = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == *name)
            .unwrap_or_else(|| panic!("{name} is on the roster"));
        let entry = resolved_entry(&dwelling, name);
        assert_eq!(entry.inverter_capacity_va, Some(expected_va), "{name}");
        assert_eq!(entry.inverter_capacity_va, equipment.inverter_capacity_va());
        let resolved_der = equipment
            .resolved_der()
            .unwrap_or_else(|| panic!("{name} reports its grid-code layer"));
        assert_eq!(entry.der_1547, Some(resolved_der), "{name}");
        assert_eq!(resolved_der.grid_code, GridCode::Ieee1547CatII);
        assert_eq!(resolved_der.inverter_priority, InverterPriority::Var);
        assert!(resolved_der.volt_var.is_some());
        assert!(resolved_der.volt_watt.is_some());
    }
    for entry in &dwelling.resolved_model().equipment {
        if der_names.iter().any(|name| **name == entry.name) {
            continue;
        }
        assert_eq!(entry.inverter_capacity_va, None, "{}", entry.name);
        assert_eq!(entry.der_1547, None, "{}", entry.name);
    }

    let parameters_before: Vec<_> = dwelling
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| entry.parameters.clone())
        .collect();
    let updated_settings: hares_equipment::Der1547Settings = serde_json::from_value(json!({
        "category": "III",
        "volt_watt": {"open_loop_response_time_s": 0.0},
        "priority": "Watt",
    }))
    .expect("the replacement settings parse");
    for (name, capacity_va) in [(&names.0, 5300.0), (&names.1, 7400.0), (&names.2, 6800.0)] {
        dwelling
            .update_der(
                name,
                &DerUpdate {
                    inverter_capacity_va: Some(capacity_va),
                    der_1547: Some(Some(updated_settings.clone())),
                },
            )
            .expect("the live update succeeds");
        let entry = resolved_entry(&dwelling, name);
        assert_eq!(entry.inverter_capacity_va, Some(capacity_va), "{name}");
        let resolved_der = entry.der_1547.expect("the updated layer resolves");
        assert_eq!(resolved_der.grid_code, GridCode::Ieee1547CatIII);
        assert_eq!(resolved_der.inverter_priority, InverterPriority::Watt);
        assert!(resolved_der.volt_var.is_none());
        assert!(resolved_der.volt_watt.is_some());
    }
    for (idx, entry) in dwelling.resolved_model().equipment.iter().enumerate() {
        assert_eq!(
            entry.parameters, parameters_before[idx],
            "{}: live DER updates leave resolved_parameters untouched",
            entry.name
        );
    }

    // Replacing the PV with a freshly built array refreshes its whole
    // resolved entry: name, identity, parameters and live DER metadata.
    let non_pv_entries_before: Vec<_> = dwelling
        .resolved_model()
        .equipment
        .iter()
        .filter(|entry| entry.name != names.0)
        .cloned()
        .collect();
    let old_pv_id = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == names.0)
        .expect("PV is on the roster")
        .descriptor()
        .id;
    let replacement_name = "PV Replacement".to_string();
    let replacement_config = PvConfig {
        equipment_id: None,
        zone_id: None,
        capacity_w: 4500.0,
        tilt_deg: Some(20.0),
        azimuth_deg: Some(180.0),
        mount_location: hares_equipment::PvMountLocation::Roof,
        attached_boundary_id: None,
        module_type: None,
        noct_c: None,
        array_type: None,
        system_losses_fraction: Some(0.14),
        inverter_efficiency: Some(0.96),
        inverter_capacity_w: None,
        inverter_capacity_va: Some(5400.0),
        power_factor: None,
        export_limit_w: None,
        surface_resolution_deg: None,
        sam_lut_path: None,
        soiling: None,
        shading: None,
        iam: None,
        inverter_model: None,
        bifacial: None,
        arrays: None,
        der_1547: Some(updated_settings),
    };
    let config = EquipmentConfig::from_typed(
        replacement_name.clone(),
        "PV".to_string(),
        replacement_config,
    )
    .expect("the replacement PV config builds");
    let mut replacement = EquipmentRegistry::new()
        .create("PV", config.clone())
        .expect("the registry creates the replacement PV");
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement initialises against the live environment");
    dwelling
        .replace_equipment(&names.0, replacement)
        .expect("the replacement joins the roster");

    let replacement_equipment = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == replacement_name)
        .expect("the replacement is on the roster");
    let entry = resolved_entry(&dwelling, &replacement_name);
    assert_eq!(entry.id, replacement_equipment.descriptor().id);
    assert_ne!(
        entry.id, old_pv_id,
        "the replacement receives a fresh identity"
    );
    assert_eq!(entry.end_use, replacement_equipment.descriptor().end_use);
    assert_eq!(entry.inverter_capacity_va, Some(5400.0));
    assert_eq!(
        entry.inverter_capacity_va,
        replacement_equipment.inverter_capacity_va()
    );
    assert_eq!(entry.der_1547, replacement_equipment.resolved_der());
    let nameplate = entry
        .parameters
        .iter()
        .find(|parameter| parameter.name == "nameplate_w")
        .expect("the replacement reports its nameplate");
    assert_eq!(nameplate.value, 4500.0);
    let non_pv_entries_after: Vec<_> = dwelling
        .resolved_model()
        .equipment
        .iter()
        .filter(|entry| entry.name != replacement_name)
        .cloned()
        .collect();
    assert_eq!(
        non_pv_entries_after, non_pv_entries_before,
        "the replacement refreshes only its own resolved entry"
    );

    // Removing and re-adding the replacement keeps the entry aligned too.
    let removed = dwelling
        .remove_equipment(&replacement_name)
        .expect("the replacement removes");
    assert!(
        dwelling
            .resolved_model()
            .equipment
            .iter()
            .all(|entry| entry.name != replacement_name),
        "the removed equipment leaves the resolved model with it"
    );
    dwelling
        .add_equipment(removed)
        .expect("the replacement re-joins the roster");
    let entry = resolved_entry(&dwelling, &replacement_name);
    assert_eq!(entry.inverter_capacity_va, Some(5400.0));
    assert_eq!(
        entry.der_1547,
        replacement_equipment_snapshot(&dwelling, &replacement_name)
    );
}

/// Replacement preserves the spec's setpoint sources only when the new
/// equipment reuses the old name; a renamed replacement has no source spec.
#[test]
fn resolved_model_replacement_preserves_setpoints_only_in_kind() {
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    let heating_before = resolved_entry(&dwelling, "Gas Furnace")
        .heating_setpoint
        .clone();
    assert!(heating_before.is_some());

    let env = dwelling.latest_env().clone();
    let replacement = |name: &str, capacity_w: f64| {
        let config = EquipmentConfig::from_typed(
            name.to_string(),
            "Gas Furnace".to_string(),
            GasFurnaceConfig {
                afue: 0.9,
                capacity_w,
                fan_power_w: Some(0.0),
                zone_id: Some(1),
                ..GasFurnaceConfig::default()
            },
        )
        .expect("the replacement furnace config builds");
        let mut equipment = EquipmentRegistry::new()
            .create("Gas Furnace", config.clone())
            .expect("the replacement furnace creates");
        equipment
            .init(&config, &env)
            .expect("the replacement furnace initializes");
        equipment
    };

    dwelling
        .replace_equipment("Gas Furnace", replacement("Gas Furnace", 12_000.0))
        .expect("the in-kind replacement joins");
    let in_kind = resolved_entry(&dwelling, "Gas Furnace");
    assert_eq!(in_kind.heating_setpoint, heating_before);
    assert_eq!(
        parameter(dwelling.resolved_model(), "Gas Furnace", "rated_capacity_w").value,
        12_000.0
    );

    dwelling
        .replace_equipment("Gas Furnace", replacement("Replacement Furnace", 14_000.0))
        .expect("the renamed replacement joins");
    let renamed = resolved_entry(&dwelling, "Replacement Furnace");
    assert_eq!(renamed.heating_setpoint, None);
    assert_eq!(renamed.cooling_setpoint, None);
    assert_eq!(
        parameter(
            dwelling.resolved_model(),
            "Replacement Furnace",
            "rated_capacity_w"
        )
        .value,
        14_000.0
    );
}

/// A returned spec-backed unit keeps its setpoint provenance when it rejoins
/// through either trait-object roster entrance, not only its schedule data.
#[test]
fn resolved_model_readded_spec_equipment_restores_setpoint_provenance() {
    for use_replacement in [false, true] {
        let mut dwelling =
            Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
        let name = "Readded Furnace";
        dwelling
            .add_equipment_spec(common::live_matrix_spec("Gas Furnace", name))
            .expect("the spec-backed furnace joins");
        let expected = resolved_entry(&dwelling, name).heating_setpoint.clone();
        assert!(expected.is_some());
        let removed = dwelling
            .remove_equipment(name)
            .expect("the furnace leaves with its retained spec");

        if use_replacement {
            dwelling
                .add_equipment_spec(common::live_matrix_spec(
                    "Electric Baseboard",
                    "Swap Target",
                ))
                .expect("the replacement target joins");
            dwelling
                .replace_equipment("Swap Target", removed)
                .expect("the returned furnace rejoins through replacement");
        } else {
            dwelling
                .add_equipment(removed)
                .expect("the returned furnace rejoins through addition");
        }

        assert_eq!(
            resolved_entry(&dwelling, name).heating_setpoint,
            expected,
            "the trait-object entrance must restore the retained spec's provenance"
        );
    }
}

/// Moving a spec-backed unit between dwellings keeps the setpoint provenance
/// and DX metadata resolved from the donor's overrides, not the destination's.
#[test]
fn resolved_model_moved_spec_equipment_keeps_donor_override_provenance() {
    let mut donor_config = config(&fixture("base.xml"));
    donor_config.settings.overrides = Some(json!({
        "Gas Furnace": {"setpoint": {"heating_setpoint_c": 22.0}},
        "Air Conditioner": {
            "number_of_speeds": 2,
            "speed_control_mode": "TwoSpeedSetpoint",
            "stage_capacities_w": [8000.0, 12000.0],
            "stage_eirs": [0.2, 0.25]
        },
    }));
    let mut donor = Dwelling::from_config(donor_config).expect("donor dwelling builds");
    let name = "Donor Furnace";
    donor
        .add_equipment_spec(common::live_matrix_spec("Gas Furnace", name))
        .expect("the donor's spec-backed furnace joins");
    assert_eq!(
        resolved_entry(&donor, name).heating_setpoint,
        Some(SetpointSource::OverrideConstant { setpoint_c: 22.0 })
    );

    let cooler_name = "Donor Cooler";
    donor
        .add_equipment_spec(common::live_matrix_spec("Air Conditioner", cooler_name))
        .expect("the donor's spec-backed cooler joins");
    let expected_stage_table = donor.hvac_stage_table(cooler_name);
    assert!(expected_stage_table.is_some());

    let removed = donor
        .remove_equipment(name)
        .expect("the furnace leaves with its retained spec");
    let removed_cooler = donor
        .remove_equipment(cooler_name)
        .expect("the cooler leaves with its retained spec");
    let mut destination =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("destination dwelling builds");
    destination
        .add_equipment(removed)
        .expect("the donor furnace joins the destination");
    destination
        .add_equipment(removed_cooler)
        .expect("the donor cooler joins the destination");

    assert_eq!(
        resolved_entry(&destination, name).heating_setpoint,
        Some(SetpointSource::OverrideConstant { setpoint_c: 22.0 }),
        "the moved equipment's metadata must not be re-resolved against the destination's overrides"
    );
    assert_eq!(
        destination.hvac_stage_table(cooler_name),
        expected_stage_table,
        "the moved DX unit keeps the stage table resolved from the donor's rating"
    );

    let removed = destination
        .remove_equipment(name)
        .expect("the furnace leaves the first destination");
    let removed_cooler = destination
        .remove_equipment(cooler_name)
        .expect("the cooler leaves the first destination");
    let mut third_config = config(&fixture("base.xml"));
    third_config.settings.overrides = Some(json!({
        "Gas Furnace": {"setpoint": {"heating_setpoint_c": 10.0}},
    }));
    let mut third = Dwelling::from_config(third_config).expect("third dwelling builds");
    third
        .add_equipment(removed)
        .expect("the furnace joins the third dwelling");
    third
        .add_equipment(removed_cooler)
        .expect("the cooler joins the third dwelling");
    assert_eq!(
        resolved_entry(&third, name).heating_setpoint,
        Some(SetpointSource::OverrideConstant { setpoint_c: 22.0 }),
        "a second move retains the original donor's provenance"
    );
    assert_eq!(
        third.hvac_stage_table(cooler_name),
        expected_stage_table,
        "a second move retains the original DX stage table"
    );
}

/// A returned DX unit's post-autosize stage table is restored with its spec
/// when it rejoins through either trait-object roster entrance.
#[test]
fn resolved_model_readded_spec_equipment_restores_hvac_stage_table() {
    for use_replacement in [false, true] {
        let mut dwelling =
            Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
        let name = "Readded Cooler";
        dwelling
            .add_equipment_spec(common::live_matrix_spec("ASHP Cooler", name))
            .expect("the spec-backed cooler joins");
        let expected = dwelling.hvac_stage_table(name);
        assert!(expected.is_some());
        let removed = dwelling
            .remove_equipment(name)
            .expect("the cooler leaves with its retained spec");
        assert!(dwelling.hvac_stage_table(name).is_none());

        if use_replacement {
            dwelling
                .add_equipment_spec(common::live_matrix_spec(
                    "Electric Baseboard",
                    "Swap Target",
                ))
                .expect("the replacement target joins");
            dwelling
                .replace_equipment("Swap Target", removed)
                .expect("the returned cooler rejoins through replacement");
        } else {
            dwelling
                .add_equipment(removed)
                .expect("the returned cooler rejoins through addition");
        }

        assert_eq!(dwelling.hvac_stage_table(name), expected);
    }
}

/// A same-name replacement keeps only setpoint sources for thermostat axes
/// the new equipment actually serves.
#[test]
fn resolved_model_replacement_drops_setpoints_the_replacement_does_not_serve() {
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("the base dwelling builds");
    assert!(
        resolved_entry(&dwelling, "Gas Furnace")
            .heating_setpoint
            .is_some()
    );

    let mut raw: std::collections::HashMap<String, hares_equipment::config::ConfigValue> =
        std::collections::HashMap::new();
    raw.insert("power_schedule_source".to_string(), "constant".into());
    raw.insert("power_constant_w".to_string(), 100.0.into());
    raw.insert("sensible_gain_fraction".to_string(), 0.0.into());
    raw.insert("zone_id".to_string(), 1.0.into());
    let config = EquipmentConfig::raw("Gas Furnace".to_string(), "ScheduledLoad".to_string(), raw);
    let mut replacement = hares_equipment::scheduled_load::ScheduledLoad::new(
        config.clone(),
        EndUse::LIGHTING,
        "Lighting",
    );
    replacement
        .init(&config, dwelling.latest_env())
        .expect("the replacement load initialises");
    dwelling
        .replace_equipment("Gas Furnace", Box::new(replacement))
        .expect("the cross-class replacement joins");

    let entry = resolved_entry(&dwelling, "Gas Furnace");
    assert_eq!(entry.end_use, EndUse::LIGHTING);
    assert_eq!(entry.heating_setpoint, None);
    assert_eq!(entry.cooling_setpoint, None);
}

/// Bulk roster removals keep the resolved entries aligned with the surviving
/// equipment, so a later DER update still refreshes the intended entry.
#[test]
fn resolved_model_tracks_end_use_removals_and_clear() {
    let profile = common::der_voltage_profile(0.0);
    let mut dwelling =
        common::build_multi_der_dwelling("2023-06-01T12:00:00-07:00", 3600, 900, &profile);
    let names = multi_der_names(&dwelling);
    let entries_before = dwelling.resolved_model().equipment.clone();

    let removed = dwelling
        .remove_equipment_by_end_use(&[EndUse::PV, EndUse::EV])
        .expect("the PV and EV remove by end use");
    assert_eq!(removed, 2);
    let live_names: Vec<_> = dwelling
        .equipment()
        .iter()
        .map(|eq| eq.descriptor().name.as_str())
        .collect();
    let resolved_names: Vec<_> = dwelling
        .resolved_model()
        .equipment
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(resolved_names, live_names);
    for entry in &dwelling.resolved_model().equipment {
        let before = entries_before
            .iter()
            .find(|before| before.name == entry.name)
            .expect("every surviving entry was present before removal");
        assert_eq!(entry, before, "{} survives unchanged", entry.name);
    }

    dwelling
        .update_der(
            &names.1,
            &DerUpdate {
                inverter_capacity_va: Some(7_600.0),
                der_1547: None,
            },
        )
        .expect("the surviving battery accepts a rating update");
    assert_eq!(
        resolved_entry(&dwelling, &names.1).inverter_capacity_va,
        Some(7_600.0),
        "the update follows the battery to its shifted roster index"
    );

    dwelling.clear_equipment().expect("the roster clears");
    assert!(dwelling.equipment().is_empty());
    assert!(dwelling.resolved_model().equipment.is_empty());
}

/// A unidirectional EV reports its live EVSE apparent-power rating in
/// `inverter_capacity_va` with `der_1547: None`, allows rating-only live
/// updates via `update_der`, and rejects installing a `der_1547` profile.
#[test]
fn resolved_model_unidirectional_ev_reports_evse_va_and_rejects_der_1547() {
    let config = common::cz6b_der_config(
        common::multi_der_simulation_config("2023-06-01T12:00:00-07:00", 3600, 900),
        Some(json!({
            "Battery": {
                "bms_mode": "\"Manual\"",
            },
            "Electric Vehicle": {
                "driver_mode": "Manual",
                "v2g_enabled": false,
                "v2l_enabled": false,
                "charger_capacity_va": 11_500.0,
            }
        })),
    );
    let mut dwelling = Dwelling::from_config(config).expect("unidirectional EV dwelling builds");
    let ev_name = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().equipment_type == "EV")
        .expect("EV present on roster")
        .descriptor()
        .name
        .clone();

    let entry = resolved_entry(&dwelling, &ev_name);
    assert_eq!(entry.inverter_capacity_va, Some(11_500.0));
    assert_eq!(entry.der_1547, None);

    let changed = dwelling
        .update_der(
            &ev_name,
            &DerUpdate {
                inverter_capacity_va: Some(9_600.0),
                der_1547: None,
            },
        )
        .expect("unidirectional EV accepts a live EVSE apparent-power rating update");
    assert!(changed);
    let updated = resolved_entry(&dwelling, &ev_name);
    assert_eq!(updated.inverter_capacity_va, Some(9_600.0));
    assert_eq!(updated.der_1547, None);

    let settings: hares_equipment::Der1547Settings =
        serde_json::from_value(json!({"category": "III"})).expect("settings parse");
    let err = dwelling
        .update_der(
            &ev_name,
            &DerUpdate {
                inverter_capacity_va: None,
                der_1547: Some(Some(settings)),
            },
        )
        .expect_err("unidirectional EV rejects installing a der_1547 layer");
    assert!(err.to_string().contains("no export"), "{err}");
    assert_eq!(resolved_entry(&dwelling, &ev_name).der_1547, None);
}

/// HPXML `<ConnectedDevice>` controller metadata reaches the assembled
/// dwelling's resolved model and `Dwelling::hvac_controller` for every HVAC
/// unit, while non-HVAC equipment reports none.
#[test]
fn connected_device_controller_metadata_reaches_resolved_model_and_accessor() {
    use hares_types::{
        HvacControllerConnectivity, HvacControllerMetadata, HvacControllerWiring,
        RemoteDrAddressability,
    };

    let dwelling = Dwelling::from_config(config(&fixture("base-hvac-connected-device.xml")))
        .expect("the connected-device dwelling builds");
    let expected = HvacControllerMetadata::new(
        HvacControllerConnectivity::Smart {
            remote_dr_addressable: RemoteDrAddressability::Addressable,
        },
        HvacControllerWiring::Unspecified,
    );

    let hvac_names = ["Gas Furnace", "Air Conditioner"];
    for name in hvac_names {
        let controller = dwelling
            .hvac_controller(name)
            .unwrap_or_else(|err| panic!("{name}: {err}"))
            .unwrap_or_else(|| panic!("{name} exposes its controller"));
        assert_eq!(controller.metadata(), expected, "{name}");
        let entry = resolved_entry(&dwelling, name);
        assert_eq!(entry.hvac_controller, Some(controller), "{name}");
    }

    let mut hvac_entries = 0;
    let mut non_hvac_entries = 0;
    for entry in &dwelling.resolved_model().equipment {
        let equipment = dwelling
            .equipment()
            .iter()
            .find(|eq| eq.descriptor().name == entry.name)
            .unwrap_or_else(|| panic!("{} is on the roster", entry.name));
        assert_eq!(
            entry.hvac_controller,
            equipment.hvac_controller(),
            "{}: resolved entry mirrors the equipment",
            entry.name
        );
        assert_eq!(
            entry.hvac_controller,
            dwelling
                .hvac_controller(&entry.name)
                .expect("lookup succeeds"),
            "{}",
            entry.name
        );
        if entry.hvac_controller.is_some() {
            hvac_entries += 1;
            assert!(hvac_names.contains(&entry.name.as_str()), "{}", entry.name);
        } else {
            non_hvac_entries += 1;
        }
    }
    assert_eq!(hvac_entries, hvac_names.len());
    assert!(
        non_hvac_entries > 0,
        "the fixture carries non-HVAC equipment with no controller"
    );
}

/// Live single-unit updates, fleet-wide updates, and equipment replacement
/// all keep `ResolvedEquipment.hvac_controller` synchronized with the
/// equipment's live controller.
#[test]
fn resolved_model_hvac_controller_refreshes_across_updates_and_replacement() {
    use hares_types::{
        HvacControllerConnectivity, HvacControllerMetadata, HvacControllerUpdate,
        HvacControllerWiring, RemoteDrAddressability,
    };

    let mut dwelling = Dwelling::from_config(config(&fixture("base-hvac-connected-device.xml")))
        .expect("the connected-device dwelling builds");

    assert!(
        dwelling
            .update_hvac_controller(
                "Gas Furnace",
                HvacControllerUpdate {
                    smart_thermostat: Some(false),
                    line_voltage_controller: Some(true),
                    ..HvacControllerUpdate::default()
                },
            )
            .expect("the furnace update applies")
    );
    let furnace = dwelling
        .hvac_controller("Gas Furnace")
        .expect("lookup succeeds")
        .expect("the furnace has a controller");
    assert_eq!(
        furnace.connectivity(),
        HvacControllerConnectivity::Conventional
    );
    assert_eq!(furnace.wiring(), HvacControllerWiring::LineVoltage);
    assert_eq!(
        resolved_entry(&dwelling, "Gas Furnace").hvac_controller,
        Some(furnace)
    );
    let ac_before = resolved_entry(&dwelling, "Air Conditioner")
        .hvac_controller
        .expect("the AC has a controller");
    assert_eq!(
        ac_before.connectivity(),
        HvacControllerConnectivity::Smart {
            remote_dr_addressable: RemoteDrAddressability::Addressable,
        }
    );

    assert_eq!(
        dwelling
            .update_all_hvac_controllers(HvacControllerUpdate {
                line_voltage_controller: Some(false),
                ..HvacControllerUpdate::default()
            })
            .expect("the fleet update applies"),
        2,
        "both HVAC units move to low-voltage wiring"
    );
    for name in ["Gas Furnace", "Air Conditioner"] {
        let controller = dwelling
            .hvac_controller(name)
            .expect("lookup succeeds")
            .expect("the unit has a controller");
        assert_eq!(
            controller.wiring(),
            HvacControllerWiring::LowVoltage,
            "{name}"
        );
        assert_eq!(
            resolved_entry(&dwelling, name).hvac_controller,
            Some(controller),
            "{name}"
        );
    }

    let metadata = HvacControllerMetadata::new(
        HvacControllerConnectivity::Smart {
            remote_dr_addressable: RemoteDrAddressability::NotAddressable,
        },
        HvacControllerWiring::Unspecified,
    );
    let replacement_config = EquipmentConfig::from_typed(
        "Gas Furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            afue: 0.9,
            capacity_w: 12_000.0,
            fan_power_w: Some(0.0),
            zone_id: Some(1),
            ..GasFurnaceConfig::default()
        },
    )
    .expect("the replacement furnace config builds")
    .with_hvac_controller(metadata);
    let mut replacement = EquipmentRegistry::new()
        .create("Gas Furnace", replacement_config.clone())
        .expect("the replacement furnace creates");
    replacement
        .init(&replacement_config, dwelling.latest_env())
        .expect("the replacement furnace initializes");
    dwelling
        .replace_equipment("Gas Furnace", replacement)
        .expect("the replacement joins the roster");

    let controller = dwelling
        .hvac_controller("Gas Furnace")
        .expect("lookup succeeds")
        .expect("the replacement has a controller");
    assert_eq!(controller.metadata(), metadata);
    assert_eq!(
        resolved_entry(&dwelling, "Gas Furnace").hvac_controller,
        Some(controller)
    );
}

/// A live spec-backed add and replacement refresh each affected resolved
/// entry (its parameters, the new spec's setpoint provenance, its live
/// controller metadata, and the PV/Battery DER rating and grid-code layer)
/// without perturbing any unrelated `ResolvedModel` section.
#[test]
fn live_spec_mutations_refresh_resolved_entries_and_preserve_unrelated_sections() {
    use hares_types::{
        HvacControllerConnectivity, HvacControllerMetadata, HvacControllerWiring,
        RemoteDrAddressability,
    };

    let mut base = config(&fixture("base.xml"));
    base.settings.overrides = Some(json!({
        "Gas Furnace": {"setpoint": {"heating_setpoint_c": 22.0}},
    }));
    let mut dwelling = Dwelling::from_config(base).expect("base dwelling builds");
    let before = dwelling.resolved_model().clone();

    let controller_metadata = HvacControllerMetadata::new(
        HvacControllerConnectivity::Smart {
            remote_dr_addressable: RemoteDrAddressability::NotAddressable,
        },
        HvacControllerWiring::Unspecified,
    );
    let mut furnace = common::sample_equipment_spec(
        "Gas Furnace",
        "Live Target",
        json!({"fraction_load_served": 0.0}),
    );
    furnace
        .typed_config
        .as_mut()
        .expect("sample furnace config is typed")
        .hvac_controller = controller_metadata;
    dwelling
        .add_equipment_spec(furnace)
        .expect("live furnace spec add succeeds");

    let entry = resolved_entry(&dwelling, "Live Target");
    let equipment = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Target")
        .expect("added furnace is live");
    assert_eq!(entry.id, equipment.descriptor().id);
    assert_eq!(entry.parameters, equipment.resolved_parameters());
    assert_eq!(
        entry.heating_setpoint,
        Some(SetpointSource::OverrideConstant { setpoint_c: 22.0 }),
        "the added spec's heating setpoint provenance comes from its override layer"
    );
    assert_eq!(
        entry
            .hvac_controller
            .expect("controller metadata captured")
            .metadata(),
        controller_metadata
    );

    // Replace the same display name with a non-DX class: the entry carries the
    // new spec's provenance (not the evicted furnace's) and no stale controller.
    let baseboard = common::sample_equipment_spec(
        "Electric Baseboard",
        "Live Target",
        json!({"fraction_load_served": 0.0}),
    );
    dwelling
        .replace_equipment_spec("Live Target", baseboard)
        .expect("live baseboard replacement succeeds");
    let entry = resolved_entry(&dwelling, "Live Target");
    assert_eq!(entry.end_use, EndUse::HVAC_HEATING);
    assert_eq!(
        entry.heating_setpoint,
        Some(SetpointSource::DefaultProfile {
            profile: SetpointSource::MANUAL_THERMOSTAT.to_string()
        }),
        "replacement entry carries the new spec's setpoint provenance, not the evicted furnace's"
    );
    let replacement = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live Target")
        .expect("replacement is live");
    assert_eq!(entry.hvac_controller, replacement.hvac_controller());
    assert_ne!(
        entry
            .hvac_controller
            .expect("baseboard exposes a controller")
            .metadata(),
        controller_metadata,
        "the replacement must not inherit the evicted furnace's controller metadata"
    );
    assert!(dwelling.hvac_stage_table("Live Target").is_none());

    // A live PV spec add captures its inverter rating and configured grid-code
    // layer; replacing it refreshes both and its resolved parameters.
    let pv = common::sample_equipment_spec(
        "PV",
        "Live PV",
        json!({
            "capacity_w": 4500.0,
            "inverter_capacity_va": 5400.0,
            "der_1547": {"category": "II"}
        }),
    );
    dwelling
        .add_equipment_spec(pv)
        .expect("live PV add succeeds");
    let entry = resolved_entry(&dwelling, "Live PV");
    let pv_equipment = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live PV")
        .expect("added PV is live");
    assert_eq!(entry.inverter_capacity_va, Some(5400.0));
    assert_eq!(
        entry.inverter_capacity_va,
        pv_equipment.inverter_capacity_va()
    );
    assert_eq!(entry.der_1547, pv_equipment.resolved_der());
    assert_eq!(
        entry
            .der_1547
            .expect("PV grid-code layer resolved")
            .grid_code,
        GridCode::Ieee1547CatII
    );
    let nameplate_before = entry
        .parameters
        .iter()
        .find(|parameter| parameter.name == "nameplate_w")
        .expect("PV reports its nameplate")
        .value;

    let replacement_pv = common::sample_equipment_spec(
        "PV",
        "Live PV",
        json!({
            "capacity_w": 6000.0,
            "inverter_capacity_va": 6500.0,
            "der_1547": {"category": "III"}
        }),
    );
    dwelling
        .replace_equipment_spec("Live PV", replacement_pv)
        .expect("live PV replacement succeeds");
    let entry = resolved_entry(&dwelling, "Live PV");
    let pv_equipment = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Live PV")
        .expect("replacement PV is live");
    assert_eq!(entry.inverter_capacity_va, Some(6500.0));
    assert_eq!(
        entry.inverter_capacity_va,
        pv_equipment.inverter_capacity_va()
    );
    assert_eq!(entry.der_1547, pv_equipment.resolved_der());
    assert_eq!(
        entry
            .der_1547
            .expect("replacement PV grid-code layer")
            .grid_code,
        GridCode::Ieee1547CatIII
    );
    let nameplate_after = entry
        .parameters
        .iter()
        .find(|parameter| parameter.name == "nameplate_w")
        .expect("replacement PV reports its nameplate")
        .value;
    assert_ne!(
        nameplate_after, nameplate_before,
        "the replacement's resolved parameters refresh from its spec"
    );

    let after = dwelling.resolved_model();
    assert_eq!(after.electrical_service, before.electrical_service);
    assert_eq!(after.zones, before.zones);
    assert_eq!(after.boundaries, before.boundaries);
    assert_eq!(after.windows, before.windows);
    assert_eq!(after.infiltration, before.infiltration);
    assert_eq!(after.natural_ventilation, before.natural_ventilation);
    assert_eq!(after.site, before.site);
    assert_eq!(after.clock, before.clock);
    assert_eq!(after.warnings, before.warnings);
}

/// A live autosized DX add captures its post-autosize `HvacStageTable`, and
/// replacing that DX unit with a non-DX class removes the table.
#[test]
fn live_dx_spec_add_captures_autosized_stage_table_and_non_dx_replace_removes_it() {
    let mut base = config(&fixture("base.xml"));
    base.settings.overrides = Some(json!({
        "Gas Furnace": {"fraction_load_served": 0.0},
        "Air Conditioner": {"fraction_load_served": 0.0},
    }));
    let mut dwelling = Dwelling::from_config(base).expect("base dwelling builds");
    dwelling
        .add_equipment_spec(common::autosized_equipment_spec(
            "ASHP Cooler",
            "Live Autosized Cooler",
            &["autosize_cooling"],
        ))
        .expect("live autosized DX add succeeds");

    let table = dwelling
        .hvac_stage_table("Live Autosized Cooler")
        .expect("the live autosized DX unit exposes its stage table");
    assert!(table.autosize, "the table records the deferred autosize");
    let capacities = table
        .stage_capacities_w
        .expect("autosizing fills the absolute stage ladder");
    assert!(!capacities.is_empty());
    assert!(capacities.iter().all(|c| c.is_finite() && *c > 0.0));
    let entry = resolved_entry(&dwelling, "Live Autosized Cooler");
    let rated = entry
        .parameters
        .iter()
        .find(|parameter| parameter.name == "rated_capacity_w")
        .expect("DX unit reports rated_capacity_w")
        .value;
    assert_eq!(
        rated.to_bits(),
        capacities.last().copied().unwrap().to_bits(),
        "the resolved capacity and stage table record the same autosized top stage"
    );

    let replacement = common::sample_equipment_spec(
        "Electric Baseboard",
        "Live Autosized Cooler",
        json!({"fraction_load_served": 0.0}),
    );
    dwelling
        .replace_equipment_spec("Live Autosized Cooler", replacement)
        .expect("replacing the DX unit with a non-DX unit succeeds");
    assert!(
        dwelling.hvac_stage_table("Live Autosized Cooler").is_none(),
        "replacing a DX unit with a non-DX unit removes the evicted stage table"
    );
    assert!(
        dwelling.hvac_stage_table("Air Conditioner").is_some(),
        "unrelated live DX stage tables survive the roster change"
    );
}

/// Setpoint reconciliation is roster metadata, not a historical name cache:
/// removal drops it, a returned spec-backed box restores it, and a plain
/// trait-object replacement cannot inherit the evictee's records.
#[test]
fn roster_mutations_keep_setpoint_reconciliation_readback_aligned() {
    let mut dwelling =
        Dwelling::from_config(config(&fixture("base.xml"))).expect("base dwelling builds");
    let original = dwelling
        .setpoints_reconciled()
        .get("Gas Furnace")
        .cloned()
        .expect("the assembled furnace has a reconciliation entry");

    let removed = dwelling
        .remove_equipment("Gas Furnace")
        .expect("the spec-backed furnace leaves");
    assert!(
        !dwelling.setpoints_reconciled().contains_key("Gas Furnace"),
        "a removed unit must not leave a phantom reconciliation entry"
    );

    dwelling
        .add_equipment(removed)
        .expect("the returned furnace rejoins");
    assert_eq!(
        dwelling.setpoints_reconciled().get("Gas Furnace"),
        Some(&original),
        "the returned spec-backed furnace restores its own reconciliation records"
    );

    let in_kind_config = EquipmentConfig::from_typed(
        "Gas Furnace".to_string(),
        "Gas Furnace".to_string(),
        GasFurnaceConfig {
            afue: 0.9,
            capacity_w: 12_000.0,
            fan_power_w: Some(0.0),
            zone_id: Some(1),
            ..GasFurnaceConfig::default()
        },
    )
    .expect("in-kind replacement config builds");
    let mut in_kind = EquipmentRegistry::new()
        .create("Gas Furnace", in_kind_config.clone())
        .expect("in-kind replacement constructs");
    in_kind
        .init(&in_kind_config, dwelling.latest_env())
        .expect("in-kind replacement initializes");
    dwelling
        .replace_equipment("Gas Furnace", in_kind)
        .expect("the same-name, in-kind replacement joins");
    assert_eq!(
        dwelling.setpoints_reconciled().get("Gas Furnace"),
        Some(&original),
        "an in-kind replacement preserves the same setpoint reconciliation contract"
    );

    let replacement_config = EquipmentConfig::from_typed(
        "Gas Furnace".to_string(),
        "ProtocolBridge".to_string(),
        hares_equipment::ProtocolBridgeConfig::default(),
    )
    .expect("plain replacement config builds");
    let mut replacement = EquipmentRegistry::new()
        .create("Protocol Bridge", replacement_config.clone())
        .expect("plain replacement constructs");
    replacement
        .init(&replacement_config, dwelling.latest_env())
        .expect("plain replacement initializes");
    dwelling
        .replace_equipment("Gas Furnace", replacement)
        .expect("the plain trait-object replacement joins");
    assert!(
        !dwelling.setpoints_reconciled().contains_key("Gas Furnace"),
        "a non-spec replacement must not inherit the evictee's reconciliation records"
    );

    dwelling.clear_equipment().expect("the roster clears");
    assert!(
        dwelling.setpoints_reconciled().is_empty(),
        "clearing the roster clears every reconciliation entry"
    );
}

// ===========================================================================
// The corrected NZERTF fixture declarations, resolved end to end
// ===========================================================================

/// The corrected NZERTF run window: 24 h on the shared 900 s step, so a
/// full day of heating and hot-water draws drives the comparisons.
const NZERTF_RUN_STEPS: usize = 96;
const NZERTF_STEP_SECONDS: f64 = 900.0;

/// The base OCHRE sample rewritten with the corrected NZERTF fixture
/// declarations: one aggregate 10,240 W DC roof array of standard fixed
/// modules attached to one inverter, supply and return ducts entirely
/// inside the living space (R-8, the full duct area) with declared
/// to-outside leakage, and the published `WaterFixturesUsageMultiplier`.
/// Each declaration is a parameter so a control can drop or neutralize it,
/// keeping every assertion deletion-sensitive.
fn nzertf_corrected_xml(
    inverter_max_power_output: Option<&str>,
    supply_leakage_percent: &str,
    return_leakage_percent: &str,
    water_fixtures_usage_multiplier: &str,
) -> String {
    let base = std::fs::read_to_string(fixture("base.xml")).expect("base.xml reads");
    // Wet-appliance draws are schedule-fed without the usage multiplier, so
    // dropping the appliances leaves the fixture and distribution draws the
    // multiplier scales as the tank's only draws.
    let edited = without_element(&base, "Appliances")
        .replace("<Units>CFM25</Units>", "<Units>Percent</Units>")
        .replacen(
            "<Value>75.0</Value>",
            &format!("<Value>{supply_leakage_percent}</Value>"),
            1,
        )
        .replacen(
            "<Value>25.0</Value>",
            &format!("<Value>{return_leakage_percent}</Value>"),
            1,
        )
        .replace(
            "<DuctLocation>attic - unvented</DuctLocation>",
            "<DuctLocation>living space</DuctLocation>",
        )
        .replacen(
            "<DuctInsulationRValue>4.0</DuctInsulationRValue>",
            "<DuctInsulationRValue>8.0</DuctInsulationRValue>",
            1,
        )
        .replacen(
            "<DuctInsulationRValue>0.0</DuctInsulationRValue>",
            "<DuctInsulationRValue>8.0</DuctInsulationRValue>",
            1,
        )
        .replacen(
            "<DuctSurfaceArea>150.0</DuctSurfaceArea>",
            "<FractionDuctArea>1.0</FractionDuctArea>",
            1,
        )
        .replacen(
            "<DuctSurfaceArea>50.0</DuctSurfaceArea>",
            "<FractionDuctArea>1.0</FractionDuctArea>",
            1,
        );
    // Every anchor must match, so a shifted base fixture fails loudly here
    // instead of silently testing an unedited sample.
    assert_eq!(
        edited
            .matches("<DuctLocation>living space</DuctLocation>")
            .count(),
        2,
        "the duct-location anchors must match"
    );
    assert_eq!(
        edited
            .matches("<FractionDuctArea>1.0</FractionDuctArea>")
            .count(),
        2,
        "the duct-area anchors must match"
    );
    assert_eq!(
        edited.matches("<Units>Percent</Units>").count(),
        2,
        "the leakage-unit anchors must match"
    );
    assert_eq!(
        edited
            .matches("<DuctInsulationRValue>8.0</DuctInsulationRValue>")
            .count(),
        2,
        "the duct-insulation anchors must match"
    );

    let inverter_rating = inverter_max_power_output
        .map(|value| format!("<MaxPowerOutput>{value}</MaxPowerOutput>"))
        .unwrap_or_default();
    let photovoltaics = format!(
        "<Photovoltaics>\
         <PVSystem>\
         <SystemIdentifier id='PVSystem1'/>\
         <Location>roof</Location>\
         <ModuleType>standard</ModuleType>\
         <Tracking>fixed</Tracking>\
         <ArrayAzimuth>180.0</ArrayAzimuth>\
         <ArrayTilt>18.4</ArrayTilt>\
         <MaxPowerOutput>10240.0</MaxPowerOutput>\
         <AttachedToInverter idref='Inverter1'/>\
         </PVSystem>\
         <Inverter>\
         <SystemIdentifier id='Inverter1'/>\
         {inverter_rating}\
         <InverterEfficiency>0.955</InverterEfficiency>\
         </Inverter>\
         </Photovoltaics>"
    );
    let edited = edited
        .replacen(
            "</WaterHeating>",
            &format!(
                "  <extension>\n            <WaterFixturesUsageMultiplier>\
                 {water_fixtures_usage_multiplier}</WaterFixturesUsageMultiplier>\n\
                 </extension>\n        </WaterHeating>"
            ),
            1,
        )
        .replacen(
            "</Systems>",
            &format!("{photovoltaics}\n      </Systems>"),
            1,
        );
    assert!(
        edited.contains("<WaterFixturesUsageMultiplier>"),
        "the water-heating extension anchor must match"
    );
    assert!(
        edited.contains("<Photovoltaics>"),
        "the systems anchor must match"
    );
    edited
}

/// Builds the corrected-NZERTF dwelling over the 24 h run window.
fn nzertf_dwelling(xml: &str) -> Dwelling {
    let (_dir, hpxml_path) = write_hpxml(xml);
    let mut config = config(&hpxml_path);
    config.settings.sim_config.duration = Duration::hours(24);
    Dwelling::from_config(config).expect("the corrected-NZERTF dwelling builds")
}

/// The corrected NZERTF PV declaration reaches the built dwelling: the
/// 10,240 W DC nameplate reads back unchanged and the inverter's explicit
/// 10,000 W `MaxPowerOutput` becomes the apparent-power rating instead of
/// the derived 10240/1.10 value an omitted rating would produce.
#[test]
fn nzertf_pv_nameplate_and_explicit_inverter_rating_reach_the_built_dwelling() {
    let dwelling = nzertf_dwelling(&nzertf_corrected_xml(
        Some("10000"),
        "0.06",
        "0.04",
        "0.9414411",
    ));
    assert_eq!(
        parameter(dwelling.resolved_model(), "PV", "nameplate_w").value,
        10240.0,
        "the declared DC nameplate must reach the built array unchanged"
    );
    assert_eq!(
        resolved_entry(&dwelling, "PV").inverter_capacity_va,
        Some(10000.0),
        "the inverter's explicit MaxPowerOutput is the apparent-power rating"
    );

    // The control drops the inverter's MaxPowerOutput: the rating then
    // derives from the array through the PVWatts DC:AC ratio, so the
    // explicit-rating assertion is deletion-sensitive.
    let control = nzertf_dwelling(&nzertf_corrected_xml(None, "0.06", "0.04", "0.9414411"));
    let derived_inverter_va = resolved_entry(&control, "PV")
        .inverter_capacity_va
        .expect("an omitted inverter rating must derive from the array");
    assert!(
        (derived_inverter_va - 10240.0 / 1.10).abs() < 1e-9,
        "an omitted inverter rating must derive from the array through the \
         PVWatts DC:AC ratio, got {derived_inverter_va}"
    );
    assert_eq!(
        parameter(control.resolved_model(), "PV", "nameplate_w").value,
        10240.0,
        "the control keeps the declared DC nameplate"
    );
}

/// The declared to-outside leakage that reached the parsed ducts, per side.
fn nzertf_duct_leakage(dwelling: &Dwelling) -> (Vec<f64>, Vec<f64>) {
    use hares_input::hpxml::DuctType;
    let mut supply = Vec::new();
    let mut ret = Vec::new();
    for zone in dwelling.blueprint().inputs().hpxml.building().zones.iter() {
        for duct in &zone.duct_systems {
            let Some(fraction) = duct.leakage_fraction else {
                continue;
            };
            match duct.duct_type {
                DuctType::Supply => supply.push(fraction),
                DuctType::Return => ret.push(fraction),
                DuctType::Unknown => {}
            }
        }
    }
    (supply, ret)
}

/// Ducts entirely inside the conditioned space never enter the heat
/// balance, whatever leakage they declare to outside: the corrected NZERTF
/// living-space ducts with 0.06 / 0.04 leakage resolve identically to
/// zero-leakage ducts: no standalone duct infiltration and no duct loss
/// on any step of a heating run.
#[test]
fn nzertf_conditioned_space_duct_leakage_stays_out_of_the_heat_balance() {
    let mut leaky = nzertf_dwelling(&nzertf_corrected_xml(
        Some("10000"),
        "0.06",
        "0.04",
        "0.9414411",
    ));
    let mut tight = nzertf_dwelling(&nzertf_corrected_xml(
        Some("10000"),
        "0.0",
        "0.0",
        "0.9414411",
    ));

    // The declarations reached the parser on the conditioned ducts, so the
    // equality that follows is not a silently dropped measurement.
    let (supply, ret) = nzertf_duct_leakage(&leaky);
    assert_eq!(
        supply,
        vec![0.06],
        "the declared supply leakage must reach the parsed ducts"
    );
    assert_eq!(
        ret,
        vec![0.04],
        "the declared return leakage must reach the parsed ducts"
    );

    let config = leaky.thermal_solver().config();
    assert_eq!(
        config.supply_duct_leakage_m3_s, 0.0,
        "conditioned-space leakage must not enter the standalone infiltration fields"
    );
    assert_eq!(
        config.return_duct_leakage_m3_s, 0.0,
        "conditioned-space leakage must not enter the standalone infiltration fields"
    );

    let mut max_heating_w = 0.0_f64;
    for _ in 0..NZERTF_RUN_STEPS {
        leaky.step().expect("the leaky dwelling steps");
        tight.step().expect("the tight dwelling steps");
        let leaky_gains = leaky.thermal_solver().component_gains();
        let tight_gains = tight.thermal_solver().component_gains();
        assert_eq!(
            leaky_gains.duct_loss_w, 0.0,
            "conditioned-space ducts must model no duct loss"
        );
        assert_eq!(
            leaky_gains.hvac_heating_w, tight_gains.hvac_heating_w,
            "the declared to-outside leakage must not move the heat balance"
        );
        assert_eq!(
            leaky_gains.hvac_cooling_w, tight_gains.hvac_cooling_w,
            "the declared to-outside leakage must not move the heat balance"
        );
        max_heating_w = max_heating_w.max(leaky_gains.hvac_heating_w);
    }
    assert!(
        max_heating_w > 0.0,
        "the January window must run heating for the comparison to be non-vacuous"
    );
}

/// The total hot-water mass the resistance tank delivers over the run
/// window, integrated from the draw telemetry.
fn nzertf_total_draw_kg(dwelling: &mut Dwelling) -> f64 {
    use hares_types::telemetry_keys as tk;
    let index = dwelling
        .equipment()
        .iter()
        .position(|eq| eq.descriptor().name == "Electric Resistance Water Heater")
        .expect("the dwelling has a water heater");
    let mut total_kg = 0.0;
    for _ in 0..NZERTF_RUN_STEPS {
        dwelling.step().expect("the dwelling steps");
        let flow_kg_s = dwelling.equipment()[index]
            .telemetry()
            .get(tk::DRAW_FLOW_RATE_KG_S)
            .expect("the tank reports its draw flow");
        total_kg += flow_kg_s * NZERTF_STEP_SECONDS;
    }
    total_kg
}

/// The published `WaterFixturesUsageMultiplier` scales the resolved
/// hot-water draw rather than being silently ignored or retuned: the
/// corrected NZERTF multiplier's 24 h draw total is 0.9414411 of a 1.0
/// control's on the same schedule.
#[test]
fn nzertf_water_fixtures_usage_multiplier_scales_the_resolved_draw() {
    const USAGE_MULTIPLIER: f64 = 0.941_441_1;

    let mut scaled = nzertf_dwelling(&nzertf_corrected_xml(
        Some("10000"),
        "0.06",
        "0.04",
        "0.9414411",
    ));
    let mut control = nzertf_dwelling(&nzertf_corrected_xml(Some("10000"), "0.06", "0.04", "1.0"));

    let scaled_kg = nzertf_total_draw_kg(&mut scaled);
    let control_kg = nzertf_total_draw_kg(&mut control);
    assert!(
        control_kg > 0.0,
        "the schedule must draw hot water for the comparison to be non-vacuous"
    );
    let observed = scaled_kg / control_kg;
    assert!(
        (observed - USAGE_MULTIPLIER).abs() < 1e-6,
        "the usage multiplier must scale the resolved draw proportionally: \
         {scaled_kg} kg against {control_kg} kg gives {observed}, \
         expected {USAGE_MULTIPLIER}"
    );
}
