//! The RL observation plan's zero-allocation, unit-metadata, and bitwise contracts.
//!
//! The plan is built once per episode from the environment's field list
//! against a built dwelling; every step reads through it into a
//! caller-owned buffer. The contracts pinned here:
//!
//! - `observe_into_allocates_nothing_after_the_first_step`: after the
//!   executor's first pass, 96 `observe_into` calls allocate nothing
//!   (the counting allocator installed on this test binary);
//! - `observation_plan_labels_reactive_power_as_si_var` and
//!   `expanded_channels_carry_their_declared_si_units`: every channel
//!   reports its declared SI unit through `ObservationPlan::field_units`;
//! - `observation_plan_matches_to_observation_vec`: the plan's values
//!   equal `to_observation_vec`'s on bits, on the dwelling-direct and the
//!   telemetry-snapshot executors, including the NaN row before the first
//!   step;
//! - the conditioned living-air, RC mass-node, EV connection and end-use
//!   channels read the values their contracts name, and the step-derived
//!   channels fail closed to NaN after both `load_checkpoint` and
//!   `SteppableFleet::restore_state` until the next completed step.

use std::path::PathBuf;

use chrono::{DateTime, Duration};
use hares_core::{Dwelling, DwellingConfig, DwellingSettings};
use hares_fleet::SteppableFleet;
use hares_input::{DefaultsSource, InputSource, WeatherInput};
use hares_types::alloc_count::{CountingAllocator, thread_allocations};
use hares_types::{BusId, ControlSignal, EvConnectionState};

mod common;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn project_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn base_xml_config() -> DwellingConfig {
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
        settings: DwellingSettings::new(
            hares_input::SimulationConfig {
                metrics_min_hvac_runtime_fraction:
                    hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
                metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
                daylight_saving: hares_input::DaylightSavingMode::default(),
                grid: Default::default(),
                max_memory_rows: None,
                scenario_seed: None,
                schedule_diversity: Default::default(),
                start_time: DateTime::parse_from_rfc3339("2019-01-01T00:00:00-07:00")
                    .expect("valid start time"),
                duration: Duration::hours(1),
                time_res: Duration::seconds(60),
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

/// Every observation field kind the base.xml dwelling can answer: the
/// scalar keys, the zone and equipment brackets, the temporal encoding,
/// the DR actor's channels (dot and bare name), and the expanded SI
/// channels (fuel power, conditioned living air, RC mass nodes, aux strip,
/// per-end-use electric and fuel rollups, and the envelope heat flows).
fn base_observation_fields(dwelling: &Dwelling) -> Vec<String> {
    let mut fields: Vec<String> = [
        "outdoor_temp",
        "outdoor_humidity_ratio",
        "total_power_w",
        "reactive_power_var",
        "panel_headroom_w",
        "panel_headroom_va",
        "grid_frequency_hz",
        "nominal_frequency_hz",
        "gas_power_w",
        "conditioned_living_air_temp_c",
        "aux_strip_frac",
        "dr_non_addressable_signals",
        "time_sin",
        "time_cos",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    for name in &telemetry.zone_names {
        for prefix in [
            "zone_temp",
            "setpoint_heat",
            "setpoint_cool",
            "zone_energy_balance",
        ] {
            fields.push(format!("{prefix}[{name}]"));
        }
    }
    for name in &telemetry.equipment_names {
        fields.push(format!("equipment_soc[{name}]"));
        fields.push(format!("equipment_power[{name}]"));
        fields.push(format!("remote_dr_addressable[{name}]"));
    }
    for id in dwelling.thermal_solver().mass_node_ids() {
        fields.push(format!("mass_node_temp[{}]", id.0));
    }
    for (position, connected) in telemetry.equipment_ev_connected.iter().enumerate() {
        if connected.is_some() {
            let name = &telemetry.equipment_names[position];
            fields.push(format!("ev_connected[{name}]"));
            fields.push(format!("ev_connected_soc[{name}]"));
        }
    }
    for end_use in hares_types::EndUse::STANDARD_END_USES {
        fields.push(format!("end_use_electric_w[{}]", end_use.as_str()));
        fields.push(format!("end_use_fuel_w[{}]", end_use.as_str()));
    }
    for channel in [
        "window_conduction",
        "window_solar",
        "wall",
        "floor",
        "roof",
        "infiltration",
        "ventilation",
        "natural_ventilation",
        "internal_gains",
    ] {
        fields.push(format!("heat_flow[{channel}]"));
    }
    fields
}

/// After the executor's first pass, 96 `observe_into` calls allocate
/// nothing on the counting allocator.
#[test]
fn observe_into_allocates_nothing_after_the_first_step() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut dwelling = Dwelling::from_config(base_xml_config_with_ev(dir.path()))
        .expect("the EV dwelling must load so its connection channels join the read");
    dwelling
        .step()
        .expect("step past the uninitialized NaN row");
    let fields = base_observation_fields(&dwelling);
    assert!(
        fields
            .iter()
            .any(|field| field.starts_with("ev_connected[")),
        "the allocation read must include the EV connection channels"
    );

    let plan = dwelling
        .observation_plan(&fields)
        .expect("every field kind resolves");

    let mut out = vec![0.0_f64; fields.len()];
    // The first pass warms the executor (lazy statics, the throttled
    // resolution warnings); it may allocate.
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the first observation read succeeds");

    let before = thread_allocations().expect("the counting allocator is installed");
    for _ in 0..96 {
        dwelling
            .observe_into(&plan, &mut out)
            .expect("every observation read succeeds");
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(after, before, "96 observe_into calls must allocate nothing");
}

/// The plan's unit metadata for `reactive_power_var` is the base SI `var`
/// and the value it reads matches `DwellingTelemetry.reactive_power_var`
/// on bits: the Arrow metadata labels the same quantity the plan reports.
#[test]
fn observation_plan_labels_reactive_power_as_si_var() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("step");
    let fields = vec!["reactive_power_var".to_string()];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("reactive_power_var resolves");
    assert_eq!(
        plan.field_units(),
        vec![hares_types::Unit::VoltAmpereReactive],
        "the reactive field's unit is the base SI var"
    );
    assert_eq!(plan.field_units()[0].symbol(), "var");

    let mut out = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the observation read succeeds");
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    assert_eq!(
        out[0].to_bits(),
        telemetry.reactive_power_var.to_bits(),
        "the planned value equals the telemetry's reactive power on bits"
    );
}

/// The plan's values equal `to_observation_vec`'s on bits: the
/// dwelling-direct executor against the telemetry-snapshot executor,
/// before the first step (all NaN) and after one.
#[test]
fn observation_plan_matches_to_observation_vec() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    let fields = base_observation_fields(&dwelling);

    // Before the first step: every value NaN, both executors.
    let plan = dwelling
        .observation_plan(&fields)
        .expect("every field kind resolves");
    let mut direct = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut direct)
        .expect("the uninitialized read succeeds");
    let snapshot = dwelling
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    assert_eq!(direct.len(), snapshot.len());
    for (a, b) in direct.iter().zip(&snapshot) {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "uninitialized rows must match on bits"
        );
        assert!(a.is_nan(), "uninitialized observation must be NaN");
    }

    // After one step: the values match on bits.
    dwelling.step().expect("the step succeeds");
    let mut direct = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut direct)
        .expect("the initialized read succeeds");
    let snapshot = dwelling
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    assert_eq!(direct.len(), snapshot.len());
    for (a, b) in direct.iter().zip(&snapshot) {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "initialized values must match on bits"
        );
    }
}

/// A base.xml dwelling with a published EV injected into its `<Systems>`
/// block, written beside the temp dir so the EV reaches the engine through
/// the same real assembly path as any other equipment.
fn base_xml_config_with_ev(dir: &std::path::Path) -> DwellingConfig {
    let src =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml must read");
    let injected = common::inject_published_ev(&src, "ObservationEV", "ObservationEVCharger");
    let path = dir.join("base_with_ev.xml");
    std::fs::write(&path, injected).expect("write the EV-injected HPXML");
    let mut config = base_xml_config();
    config.hpxml = InputSource::Path(path);
    config
}

/// A cold-weather dwelling with an electric heat-pump backup element.
fn ashp_xml_config() -> DwellingConfig {
    let mut config = base_xml_config();
    config.hpxml =
        InputSource::Path(project_root().join("tests/fixtures/parity/cz4a_ashp_hpwh/building.xml"));
    config.weather = WeatherInput::Path(project_root().join("data/examples/USA_CO_Denver.epw"));
    config.settings.sim_config.start_time =
        DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00").expect("valid start time");
    config.settings.sim_config.duration = Duration::hours(48);
    config.settings.sim_config.time_res = Duration::hours(1);
    config
}

/// The single conditioned zone's own temperature is the
/// `conditioned_living_air_temp_c` channel on bits, on both executors.
#[test]
fn conditioned_living_air_temp_matches_the_single_conditioned_zone() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("step");
    let fields = vec![
        "conditioned_living_air_temp_c".to_string(),
        "zone_temp[Indoor]".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the fields resolve");
    let mut out = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the observation read succeeds");
    assert_eq!(
        out[0].to_bits(),
        out[1].to_bits(),
        "a single conditioned zone's living-air channel is 0-ULP with zone_temp[Indoor]"
    );
    let snapshot = dwelling
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    assert_eq!(snapshot[0].to_bits(), out[0].to_bits());
}

/// An end use the dwelling has no equipment for reads exactly 0.0, and an
/// unknown end-use key is rejected at plan build.
#[test]
fn end_use_channels_zero_for_absent_and_reject_unknown() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("step");
    let fields = vec![
        "end_use_electric_w[spa_heater]".to_string(),
        "end_use_fuel_w[spa_heater]".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the fields resolve");
    let mut out = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the observation read succeeds");
    assert_eq!(out, vec![0.0, 0.0], "an absent end use reads exactly 0.0");

    let err = dwelling
        .observation_plan(&["end_use_electric_w[not_an_end_use]".to_string()])
        .err()
        .expect("an unknown end use must fail at plan build");
    assert!(
        err.to_string().contains("unknown end use"),
        "the error names the unknown end use, got: {err}"
    );
}

/// Every RC mass node temperature the plan resolves equals the solver's
/// state vector for that node on bits, on both executors.
#[test]
fn mass_node_temperatures_match_the_solver_state_vector() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("step");
    let ids = dwelling.thermal_solver().mass_node_ids();
    assert!(
        !ids.is_empty(),
        "the base dwelling carries non-air RC thermal mass nodes"
    );
    let fields: Vec<String> = ids
        .iter()
        .map(|id| format!("mass_node_temp[{}]", id.0))
        .collect();
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the fields resolve");
    let mut out = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the observation read succeeds");
    for (slot, id) in out.iter().zip(&ids) {
        let expected = dwelling
            .thermal_solver()
            .node_temperature(*id)
            .expect("the node is in the solver");
        assert_eq!(
            slot.to_bits(),
            expected.to_bits(),
            "mass node {} matches the state vector on bits",
            id.0
        );
    }
}

/// Every heat-flow label reads its own envelope component-gain field on
/// both executors, rather than merely agreeing with a shared mis-mapping.
#[test]
fn heat_flow_channels_match_the_envelope_component_gains() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("step");
    let gains = dwelling.thermal_solver().component_gains();
    let cases = [
        ("window_conduction", gains.window_heat_gain_w),
        ("window_solar", gains.window_solar_w),
        ("wall", gains.wall_heat_gain_w),
        ("floor", gains.floor_heat_gain_w),
        ("roof", gains.roof_heat_gain_w),
        ("infiltration", gains.infiltration_w),
        ("ventilation", gains.ventilation_w),
        ("natural_ventilation", gains.natural_ventilation_w),
        ("internal_gains", gains.internal_gain_w),
    ];
    let fields: Vec<String> = cases
        .iter()
        .map(|(label, _)| format!("heat_flow[{label}]"))
        .collect();
    let plan = dwelling
        .observation_plan(&fields)
        .expect("every heat-flow path resolves");
    let mut live = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the live read succeeds");
    let snapshot = dwelling
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    for (idx, (label, expected)) in cases.iter().enumerate() {
        assert_eq!(
            live[idx].to_bits(),
            expected.to_bits(),
            "heat_flow[{label}] reads its component gain on bits"
        );
        assert_eq!(
            snapshot[idx].to_bits(),
            expected.to_bits(),
            "the snapshot's heat_flow[{label}] reads its component gain on bits"
        );
    }
}

/// Whole-home fuel power is the completed step's own value, and each fuel
/// rollup reads only equipment declaring that standard end use.
#[test]
fn fuel_channels_match_step_output_and_typed_end_use_membership() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    let end_uses = hares_types::EndUse::STANDARD_END_USES;
    let mut fields = vec!["gas_power_w".to_string()];
    fields.extend(
        end_uses
            .iter()
            .map(|end_use| format!("end_use_fuel_w[{}]", end_use.as_str())),
    );
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the fuel fields resolve");
    let mut live = vec![0.0_f64; fields.len()];
    let mut saw_combustion = false;
    for _ in 0..60 {
        let step = dwelling.step().expect("step");
        dwelling
            .observe_into(&plan, &mut live)
            .expect("the live read succeeds");
        assert_eq!(
            live[0].to_bits(),
            step.gas_power_w.to_bits(),
            "gas_power_w is the completed step's fuel power on bits"
        );
        let snapshot = dwelling
            .telemetry()
            .expect("telemetry builds")
            .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
            .expect("the snapshot read succeeds");
        for (position, end_use) in end_uses.iter().enumerate() {
            let expected: f64 = dwelling
                .equipment()
                .iter()
                .filter(|eq| eq.descriptor().end_use == *end_use)
                .map(|eq| {
                    eq.core_output()
                        .flows
                        .fuel_w
                        .map_or(0.0, |fuel| fuel.consumption_w)
                })
                .sum();
            assert_eq!(
                live[position + 1],
                expected,
                "the {} fuel rollup matches its typed equipment membership",
                end_use.as_str()
            );
            assert_eq!(
                snapshot[position + 1].to_bits(),
                live[position + 1].to_bits(),
                "the {} fuel rollup matches on both executors",
                end_use.as_str()
            );
        }
        saw_combustion |= step.gas_power_w > 0.0;
        if saw_combustion {
            break;
        }
    }
    assert!(
        saw_combustion,
        "the winter fixture must exercise a firing combustion device"
    );
}

/// The aggregate strip fraction is delivered electric backup power divided
/// by its rating, and a checkpoint restore invalidates it until the next step.
#[test]
fn aux_strip_fraction_matches_delivery_and_fails_closed_after_restore() {
    let mut dwelling = Dwelling::from_config(ashp_xml_config()).expect("the ASHP dwelling loads");
    let fields = vec!["aux_strip_frac".to_string()];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the strip field resolves");
    let mut live = vec![0.0_f64];
    let mut saw_delivery = false;
    for _ in 0..24 {
        dwelling.step().expect("the ASHP dwelling steps");
        dwelling
            .observe_into(&plan, &mut live)
            .expect("the live read succeeds");
        let (delivered_w, rated_w) = dwelling
            .equipment()
            .iter()
            .filter_map(|eq| eq.aux_strip_power_and_rating_w())
            .fold(
                (0.0, 0.0),
                |(delivered, rated), (unit_delivered, unit_rated)| {
                    (delivered + unit_delivered, rated + unit_rated)
                },
            );
        assert!(rated_w > 0.0, "the fixture has electric backup hardware");
        let expected = (delivered_w / rated_w).clamp(0.0, 1.0);
        assert_eq!(
            live[0].to_bits(),
            expected.to_bits(),
            "the aggregate is delivered strip power divided by rated strip power"
        );
        let snapshot = dwelling
            .telemetry()
            .expect("telemetry builds")
            .to_observation_vec(&["aux_strip_frac"])
            .expect("the snapshot read succeeds");
        assert_eq!(snapshot[0].to_bits(), live[0].to_bits());
        saw_delivery |= live[0] > 0.0;
        if saw_delivery {
            break;
        }
    }
    assert!(
        saw_delivery,
        "the cold fixture must run its electric backup element"
    );

    let checkpoint = dwelling.save_checkpoint().expect("save the checkpoint");
    dwelling.load_checkpoint(checkpoint).expect("restore");
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the restored read succeeds");
    assert!(
        live[0].is_nan(),
        "a restored dwelling has no committed strip delivery"
    );
    dwelling.step().expect("the post-restore step");
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the post-restore read succeeds");
    assert!(
        live[0].is_finite(),
        "the next completed step restores a valid strip fraction"
    );
}

/// After `load_checkpoint`, the step-derived channels fail closed to NaN
/// until the next completed step, while state-backed channels stay valid.
#[test]
fn load_checkpoint_fails_step_derived_channels_closed_until_the_next_step() {
    let mut source = Dwelling::from_config(base_xml_config()).expect("source loads");
    for _ in 0..2 {
        source.step().expect("source step");
    }
    let checkpoint = source.save_checkpoint().expect("save the checkpoint");

    let mut target = Dwelling::from_config(base_xml_config()).expect("target loads");
    target.step().expect("target step");

    let gated = [
        "gas_power_w",
        "end_use_electric_w[hvac_heating]",
        "end_use_fuel_w[hvac_heating]",
        "heat_flow[wall]",
    ];
    let gated_fields: Vec<String> = gated.iter().map(|field| (*field).to_string()).collect();
    let gated_plan = target
        .observation_plan(&gated_fields)
        .expect("the gated fields resolve before restore");
    let state_backed = ["zone_temp[Indoor]", "conditioned_living_air_temp_c"];
    let state_fields: Vec<String> = state_backed
        .iter()
        .map(|field| (*field).to_string())
        .collect();
    let state_plan = target
        .observation_plan(&state_fields)
        .expect("the state-backed fields resolve before restore");
    target.load_checkpoint(checkpoint).expect("restore");
    let mut direct = vec![0.0_f64; gated.len()];
    target
        .observe_into(&gated_plan, &mut direct)
        .expect("the live restored read succeeds");
    for value in direct {
        assert!(
            value.is_nan(),
            "a live post-restore step-derived channel must be NaN, got {value}"
        );
    }
    let restored = target
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&gated)
        .expect("the snapshot read succeeds");
    for value in restored {
        assert!(
            value.is_nan(),
            "a post-restore step-derived channel must be NaN, got {value}"
        );
    }

    let mut direct_state = vec![0.0_f64; state_backed.len()];
    target
        .observe_into(&state_plan, &mut direct_state)
        .expect("the live state-backed restored read succeeds");
    for value in direct_state {
        assert!(
            value.is_finite(),
            "a live state-backed channel stays valid after restore, got {value}"
        );
    }
    let restored = target
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&state_backed)
        .expect("the snapshot read succeeds");
    for value in restored {
        assert!(
            value.is_finite(),
            "a state-backed channel stays valid after a restore, got {value}"
        );
    }

    target.step().expect("the post-restore step");
    let mut direct = vec![0.0_f64; gated.len()];
    target
        .observe_into(&gated_plan, &mut direct)
        .expect("the live post-restore step read succeeds");
    for value in direct {
        assert!(
            value.is_finite(),
            "a live step-derived channel is valid after a completed step, got {value}"
        );
    }
    let after = target
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&gated)
        .expect("the snapshot read succeeds");
    for value in after {
        assert!(
            value.is_finite(),
            "a step-derived channel is valid after a completed step, got {value}"
        );
    }
}

/// The public warm-up entry rewinds to production step 0 without publishing
/// the replay's last-step diagnostics as production's initial state.
#[test]
fn public_warmup_rewind_invalidates_step_diagnostics() {
    let mut config = base_xml_config();
    config.settings.sim_config.duration = Duration::hours(24);
    config.settings.sim_config.time_res = Duration::hours(1);
    let mut dwelling = Dwelling::from_config(config).expect("the dwelling loads");
    dwelling
        .run_warmup_converged(&hares_input::WarmupConfig {
            max_days: 1,
            ..Default::default()
        })
        .expect("the public warm-up completes");

    assert!(
        !dwelling
            .telemetry()
            .expect("telemetry builds")
            .diagnostics_valid,
        "the warm-up replay's diagnostics must not be valid at production step 0"
    );
}

/// `SteppableFleet::restore_state` takes the same fail-closed path: the
/// restored home's step-derived channels report NaN until its next step.
#[test]
fn fleet_restore_fails_step_derived_channels_closed_until_the_next_step() {
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(vec![base_xml_config()], 1).expect("the fleet builds");
    assert!(
        build_errors.is_empty(),
        "every config builds: {build_errors:?}"
    );
    for _ in 0..2 {
        fleet.step().expect("fleet step");
    }
    let snapshot = fleet.snapshot_state(None).expect("snapshot the fleet");
    fleet
        .restore_state(&snapshot, None)
        .expect("restore the fleet");

    let gated = [
        "gas_power_w",
        "end_use_electric_w[hvac_heating]",
        "end_use_fuel_w[hvac_heating]",
        "heat_flow[wall]",
    ];
    let restored = fleet
        .telemetry(0)
        .expect("telemetry builds")
        .to_observation_vec(&gated)
        .expect("the snapshot read succeeds");
    for value in restored {
        assert!(
            value.is_nan(),
            "a fleet-restored step-derived channel must be NaN, got {value}"
        );
    }

    fleet.step().expect("the post-restore fleet step");
    let after = fleet
        .telemetry(0)
        .expect("telemetry builds")
        .to_observation_vec(&gated)
        .expect("the snapshot read succeeds");
    for value in after {
        assert!(
            value.is_finite(),
            "a fleet step-derived channel is valid after a completed step, got {value}"
        );
    }
}

/// The EV channels distinguish `HomePluggedIn` from `AwayPluggedIn` and
/// `Disconnected`, while the legacy SOC channels stay physical, and the
/// live and snapshot executors match on bits.
#[test]
fn ev_connection_channels_distinguish_home_away_and_disconnected() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut dwelling =
        Dwelling::from_config(base_xml_config_with_ev(dir.path())).expect("the EV dwelling loads");
    dwelling.step().expect("step");
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    let position = telemetry
        .equipment_ev_connected
        .iter()
        .position(|connected| connected.is_some())
        .expect("the dwelling carries an EV");
    let ev_name = telemetry.equipment_names[position].clone();

    let fields = vec![
        format!("ev_connected[{ev_name}]"),
        format!("ev_connected_soc[{ev_name}]"),
        format!("equipment_soc[{ev_name}]"),
        "ev_connected".to_string(),
        "ev_connected_soc".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the fields resolve");
    let units: Vec<&str> = plan
        .field_units()
        .iter()
        .map(|unit| unit.symbol())
        .collect();
    assert_eq!(
        units,
        vec!["bool", "fraction", "fraction", "bool", "fraction"]
    );
    let mut out = vec![0.0_f64; fields.len()];

    dwelling
        .observe_into(&plan, &mut out)
        .expect("the home read succeeds");
    assert_eq!(out[0], 1.0, "a home-plugged EV is connected");
    let home_soc = out[1];
    assert!(home_soc.is_finite(), "a home-plugged EV reports its SOC");
    assert_eq!(
        out[2].to_bits(),
        home_soc.to_bits(),
        "the legacy equipment_soc keeps the physical SOC"
    );
    assert_eq!(out[3], 1.0, "the bare alias reads the same EV");
    assert_eq!(out[4].to_bits(), home_soc.to_bits());

    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::EvPlugIn {
                state: EvConnectionState::Disconnected,
            },
            None,
        )
        .expect("the disconnect is accepted");
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the disconnected read succeeds");
    assert_eq!(out[0], 0.0, "a disconnected EV is not connected");
    assert!(
        out[1].is_nan(),
        "a disconnected EV has no connected-only SOC"
    );
    assert!(
        out[2].is_finite(),
        "the legacy SOC stays physical while disconnected"
    );

    dwelling
        .apply_control_validated(
            &ev_name,
            ControlSignal::EvPlugIn {
                state: EvConnectionState::AwayPluggedIn,
            },
            None,
        )
        .expect("the away transition is accepted after disconnecting");
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the away read succeeds");
    assert_eq!(out[0], 0.0, "an away-charging EV is not connected");
    assert!(out[1].is_nan(), "an away EV has no connected-only SOC");
    assert!(
        out[2].is_finite(),
        "the legacy SOC stays physical while away"
    );

    let snapshot = dwelling
        .telemetry()
        .expect("telemetry builds")
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    for (live, snap) in out.iter().zip(&snapshot) {
        assert_eq!(
            live.to_bits(),
            snap.to_bits(),
            "the live and snapshot EV channels match on bits"
        );
    }
}

/// Bare connection aliases require one unambiguous EV: no EV and two EVs
/// are plan-build errors, while the named forms disambiguate a multi-EV home
/// on both the live and snapshot executors.
#[test]
fn ev_connection_aliases_require_one_unambiguous_ev() {
    let dwelling = Dwelling::from_config(base_xml_config()).expect("the no-EV dwelling loads");
    for field in ["ev_connected", "ev_connected_soc"] {
        let err = dwelling
            .observation_plan(&[field.to_string()])
            .err()
            .expect("a bare alias without an EV must fail at plan build");
        assert!(err.to_string().contains("requires an EV"), "{err}");
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let src =
        std::fs::read_to_string(project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"))
            .expect("base.xml must read");
    let injected = common::inject_published_ev(&src, "ObservationEV", "ObservationEVCharger");
    let second_vehicle = "<Vehicle>\
         <SystemIdentifier id=\"SecondEV\"/>\
         <VehicleType><BatteryElectricVehicle>\
         <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>\
         <ConnectedCharger idref=\"SecondEVCharger\"/>\
         </BatteryElectricVehicle></VehicleType>\
         </Vehicle>";
    let second_charger = "<ElectricVehicleCharger>\
         <SystemIdentifier id=\"SecondEVCharger\"/>\
         <ChargingLevel>2</ChargingLevel>\
         <ChargingPower>11500</ChargingPower>\
         </ElectricVehicleCharger>";
    let injected = injected
        .replace("</Vehicles>", &format!("{second_vehicle}</Vehicles>"))
        .replace(
            "</ElectricVehicleChargers>",
            &format!("{second_charger}</ElectricVehicleChargers>"),
        );
    let path = dir.path().join("base_with_two_evs.xml");
    std::fs::write(&path, injected).expect("write the two-EV HPXML");
    let mut config = base_xml_config();
    config.hpxml = InputSource::Path(path);
    let mut dwelling = Dwelling::from_config(config).expect("the two-EV dwelling loads");
    dwelling.step().expect("step");

    for field in ["ev_connected", "ev_connected_soc"] {
        let err = dwelling
            .observation_plan(&[field.to_string()])
            .err()
            .expect("a bare alias with two EVs must be ambiguous");
        assert!(err.to_string().contains("ambiguous"), "{err}");
        let snapshot_err = dwelling
            .telemetry()
            .expect("telemetry builds")
            .to_observation_vec(&[field])
            .expect_err("the snapshot's bare alias is ambiguous too");
        assert!(
            snapshot_err.to_string().contains("ambiguous"),
            "{snapshot_err}"
        );
    }

    let telemetry = dwelling.telemetry().expect("telemetry builds");
    let ev_names: Vec<&str> = telemetry
        .equipment_names
        .iter()
        .enumerate()
        .filter(|(position, _)| telemetry.equipment_ev_connected[*position].is_some())
        .map(|(_, name)| name.as_str())
        .collect();
    assert_eq!(ev_names.len(), 2, "both injected vehicles are EV equipment");
    let fields: Vec<String> = ev_names
        .iter()
        .flat_map(|name| {
            [
                format!("ev_connected[{name}]"),
                format!("ev_connected_soc[{name}]"),
            ]
        })
        .collect();
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the named forms resolve each EV");
    let mut live = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the named live reads succeed");
    let snapshot = telemetry
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the named snapshot reads succeed");
    for (index, (live_value, snapshot_value)) in live.iter().zip(&snapshot).enumerate() {
        assert_eq!(live_value.to_bits(), snapshot_value.to_bits());
        if index % 2 == 0 {
            assert_eq!(*live_value, 1.0, "each named EV is home plugged in");
        } else {
            assert!(live_value.is_finite(), "each named EV reports its SOC");
        }
    }
}

/// The legacy `ev_soc` alias retains physical SOC when the connected-only
/// channel withholds it, using the alias's canonical equipment name.
#[test]
fn legacy_ev_soc_alias_stays_physical_while_disconnected() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut dwelling =
        Dwelling::from_config(base_xml_config_with_ev(dir.path())).expect("the EV dwelling loads");
    dwelling.step().expect("step");
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    let position = telemetry
        .equipment_ev_connected
        .iter()
        .position(|connected| connected.is_some())
        .expect("the dwelling carries an EV");
    let mut ev = dwelling
        .remove_equipment(&telemetry.equipment_names[position])
        .expect("the EV removes for its canonical rename");
    ev.rename("Electric Vehicle".to_string());
    dwelling
        .add_equipment(ev)
        .expect("the canonically named EV rejoins");

    let fields = vec![
        "ev_soc".to_string(),
        "ev_connected_soc[Electric Vehicle]".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the legacy alias and connected-only field resolve");
    let mut out = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the home read succeeds");
    assert_eq!(out[0].to_bits(), out[1].to_bits());

    dwelling
        .apply_control_validated(
            "Electric Vehicle",
            ControlSignal::EvPlugIn {
                state: EvConnectionState::Disconnected,
            },
            None,
        )
        .expect("the disconnect is accepted");
    dwelling
        .observe_into(&plan, &mut out)
        .expect("the disconnected read succeeds");
    assert!(out[0].is_finite(), "the legacy alias keeps physical SOC");
    assert!(out[1].is_nan(), "connected-only SOC is withheld");
}

/// Every expanded channel carries its declared SI unit in `field_units`,
/// the same vocabulary the catalogue reports with.
#[test]
fn expanded_channels_carry_their_declared_si_units() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("step");
    let fields = vec![
        "gas_power_w".to_string(),
        "conditioned_living_air_temp_c".to_string(),
        "aux_strip_frac".to_string(),
        "end_use_electric_w[hvac_heating]".to_string(),
        "end_use_fuel_w[hvac_heating]".to_string(),
        "heat_flow[wall]".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the fields resolve");
    let units: Vec<&str> = plan
        .field_units()
        .iter()
        .map(|unit| unit.symbol())
        .collect();
    assert_eq!(
        units,
        vec!["W", "C", "fraction", "W", "W", "W"],
        "the expanded channels report their declared SI units"
    );

    let ids = dwelling.thermal_solver().mass_node_ids();
    let id = ids
        .first()
        .expect("the base dwelling carries RC thermal mass");
    let plan = dwelling
        .observation_plan(&[format!("mass_node_temp[{}]", id.0)])
        .expect("the mass node field resolves");
    assert_eq!(plan.field_units()[0].symbol(), "C");
}

/// A base.xml config with an explicit 100 A split-phase service, so headroom
/// channels have a declared breaker capacity.
fn rated_base_xml_config() -> DwellingConfig {
    let mut config = base_xml_config();
    config.settings.sim_config.grid.service = Some(hares_types::ElectricalService {
        main_breaker_a: Some(100),
        ..hares_types::ElectricalService::north_america_split_phase()
    });
    config
}

/// A synthetic dwelling with a declared split-phase breaker and a fixed
/// 10 kW unity-power-factor load: enough to assert exact headroom deltas.
fn rated_synthetic_dwelling(tag: &str, main_breaker_a: u32) -> Dwelling {
    let dir = tempfile::tempdir().expect("temp dir");
    let toml_path = dir.path().join(format!("{tag}.toml"));
    let service_section = format!(
        "[simulation.grid]\nservice = {{ line_to_neutral_v = 120.0, \
         line_to_line_v = 240.0, standard = \"nec\", \
         busbar_rule = \"nec120_percent_opposite_ends\", \
         main_breaker_a = {main_breaker_a} }}\n\n"
    );
    let toml = common::synthetic_dwelling_toml(9402, 600, None)
        .replace("[geometry]", &format!("{service_section}[geometry]"));
    std::fs::write(&toml_path, toml).expect("the synthetic TOML writes");
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("the dwelling builds");
    common::add_scheduled_load(
        &mut dwelling,
        "Fixed Load",
        10_000.0,
        BusId::MAIN,
        "Lighting",
    );
    dwelling
}

/// The panel headroom channels report their declared SI units, agree bitwise
/// across the live plan, telemetry snapshot and `to_observation_vec`, and
/// reflect a live 100 A -> 200 A upgrade at fixed Q = 0 as +24 000 W / +24 000 VA
/// without rebuilding the plan. Rated steady-state reads allocate nothing.
#[test]
fn panel_headroom_channels_report_units_and_live_upgrade_delta() {
    let mut dwelling = rated_synthetic_dwelling("panel-headroom-delta", 100);
    dwelling.step().expect("the first step completes");
    let fields = vec![
        "panel_headroom_w".to_string(),
        "panel_headroom_va".to_string(),
    ];
    let plan = dwelling
        .observation_plan(&fields)
        .expect("both headroom channels resolve");
    assert_eq!(
        plan.field_units(),
        vec![hares_types::Unit::Watt, hares_types::Unit::VoltAmpere]
    );
    assert_eq!(plan.field_units()[0].symbol(), "W");
    assert_eq!(plan.field_units()[1].symbol(), "VA");

    let mut live = vec![0.0_f64; 2];
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the live read succeeds");
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    assert_eq!(
        telemetry.reactive_power_var, 0.0,
        "the load is unity power factor"
    );
    assert_eq!(live[0], 14_000.0, "24 000 VA capacity minus 10 000 W");
    assert_eq!(live[1], 14_000.0);
    assert_eq!(live[0].to_bits(), telemetry.panel_headroom_w.to_bits());
    assert_eq!(live[1].to_bits(), telemetry.panel_headroom_va.to_bits());
    let snapshot = telemetry
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    assert_eq!(live[0].to_bits(), snapshot[0].to_bits());
    assert_eq!(live[1].to_bits(), snapshot[1].to_bits());

    let before = thread_allocations().expect("the counting allocator is installed");
    for _ in 0..96 {
        dwelling
            .observe_into(&plan, &mut live)
            .expect("every rated observation read succeeds");
    }
    let after = thread_allocations().expect("the counting allocator is installed");
    assert_eq!(
        after, before,
        "rated headroom arithmetic must not allocate in steady state"
    );

    dwelling
        .upgrade_panel(200, None)
        .expect("the live upgrade applies");
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the upgraded live read succeeds");
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    assert_eq!(live[0], 38_000.0, "48 000 VA capacity minus 10 000 W");
    assert_eq!(live[1], 38_000.0);
    assert_eq!(
        live[0] - 14_000.0,
        24_000.0,
        "the upgrade adds +24 000 W at fixed Q = 0"
    );
    assert_eq!(live[1] - 14_000.0, 24_000.0, "+24 000 VA at fixed Q = 0");
    assert_eq!(live[0].to_bits(), telemetry.panel_headroom_w.to_bits());
    assert_eq!(live[1].to_bits(), telemetry.panel_headroom_va.to_bits());
    let snapshot = telemetry
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the upgraded snapshot read succeeds");
    assert_eq!(live[0].to_bits(), snapshot[0].to_bits());
    assert_eq!(live[1].to_bits(), snapshot[1].to_bits());
}

/// Headroom channels derive from restored state rather than completed-step
/// diagnostics, so they stay readable immediately after a checkpoint or fleet
/// snapshot restore, including a mid-run panel upgrade, while the step-derived
/// channels remain NaN.
#[test]
fn panel_headroom_remains_readable_after_checkpoint_and_fleet_restore() {
    let fields = vec![
        "panel_headroom_w".to_string(),
        "panel_headroom_va".to_string(),
    ];
    let field_refs: Vec<&str> = fields.iter().map(String::as_str).collect();

    let mut source = Dwelling::from_config(rated_base_xml_config()).expect("source loads");
    for _ in 0..2 {
        source.step().expect("source steps");
    }
    let before_upgrade = source
        .telemetry()
        .expect("source telemetry")
        .to_observation_vec(&field_refs)
        .expect("source snapshot before upgrade");
    source
        .upgrade_panel(200, None)
        .expect("the live panel upgrade applies");
    let checkpoint = source.save_checkpoint().expect("checkpoint saves");
    let source_values = source
        .telemetry()
        .expect("source telemetry")
        .to_observation_vec(&field_refs)
        .expect("source snapshot");
    assert!(
        source_values.iter().all(|value| value.is_finite()),
        "the rated source reports finite headroom"
    );
    assert_ne!(
        source_values, before_upgrade,
        "the source's headroom must reflect the upgraded panel"
    );

    let mut restored = Dwelling::from_config(rated_base_xml_config()).expect("restored loads");
    restored.step().expect("restored warms a step");
    let plan = restored
        .observation_plan(&fields)
        .expect("headroom fields resolve before restore");
    restored
        .load_checkpoint(checkpoint)
        .expect("checkpoint restores");
    let mut live = vec![0.0_f64; 2];
    restored
        .observe_into(&plan, &mut live)
        .expect("the restored live read succeeds");
    let snapshot = restored
        .telemetry()
        .expect("restored telemetry")
        .to_observation_vec(&field_refs)
        .expect("restored snapshot");
    for (index, (live_value, snapshot_value)) in live.iter().zip(&snapshot).enumerate() {
        assert!(
            live_value.is_finite(),
            "restored channel {index} must not be gated to NaN"
        );
        assert_eq!(
            live_value.to_bits(),
            snapshot_value.to_bits(),
            "restored channel {index} matches across executors"
        );
        assert_eq!(
            live_value.to_bits(),
            source_values[index].to_bits(),
            "restored channel {index} equals the written run's value"
        );
    }

    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(vec![rated_base_xml_config()], 1).expect("the fleet builds");
    assert!(
        build_errors.is_empty(),
        "every fleet config builds: {build_errors:?}"
    );
    for _ in 0..2 {
        fleet.step().expect("fleet step");
    }
    let fleet_before_snapshot = fleet
        .telemetry(0)
        .expect("fleet telemetry")
        .to_observation_vec(&field_refs)
        .expect("fleet snapshot read before saving");
    let fleet_snapshot = fleet.snapshot_state(None).expect("fleet snapshot");
    fleet
        .restore_state(&fleet_snapshot, None)
        .expect("fleet restore");
    let restored_fleet = fleet
        .telemetry(0)
        .expect("fleet telemetry")
        .to_observation_vec(&field_refs)
        .expect("fleet snapshot read");
    assert!(
        restored_fleet.iter().all(|value| value.is_finite()),
        "fleet-restored headroom stays readable immediately: {restored_fleet:?}"
    );
    for (index, (restored_value, saved_value)) in restored_fleet
        .iter()
        .zip(&fleet_before_snapshot)
        .enumerate()
    {
        assert_eq!(
            restored_value.to_bits(),
            saved_value.to_bits(),
            "fleet-restored channel {index} equals the pre-save value on bits"
        );
    }
}

/// The remote DR addressability channels report `1.0`, `0.0`, and `NaN` for
/// addressable HVAC, explicitly not-addressable HVAC, and unspecified or
/// non-HVAC equipment respectively, and a live controller update is visible to
/// both the live and snapshot observation executors on bits.
#[test]
fn remote_dr_addressability_channels_match_live_and_snapshot_after_controller_update() {
    let mut dwelling = Dwelling::from_config(base_xml_config()).expect("base.xml must load");
    dwelling.step().expect("the initial step");
    let telemetry = dwelling.telemetry().expect("telemetry builds");
    let names = telemetry.equipment_names.clone();
    let hvac_names: Vec<String> = names
        .iter()
        .filter(|name| {
            dwelling
                .hvac_controller(name)
                .expect("the named equipment exists")
                .is_some()
        })
        .cloned()
        .collect();
    let non_hvac = names
        .iter()
        .find(|name| {
            dwelling
                .hvac_controller(name)
                .expect("the named equipment exists")
                .is_none()
        })
        .cloned()
        .expect("the fixture carries non-HVAC equipment");
    assert!(
        hvac_names.len() >= 2,
        "the fixture carries at least two thermostat-owning HVAC units"
    );
    for name in &hvac_names {
        let position = names
            .iter()
            .position(|candidate| candidate == name)
            .expect("the HVAC unit has a telemetry position");
        assert!(
            telemetry.equipment_remote_dr_addressable[position].is_nan(),
            "{name}: unspecified HVAC addressability is NaN"
        );
    }

    let addressable = hvac_names[0].clone();
    let not_addressable = hvac_names[1].clone();
    let mut fields = vec!["dr_non_addressable_signals".to_string()];
    fields.extend(
        names
            .iter()
            .map(|name| format!("remote_dr_addressable[{name}]")),
    );
    let plan = dwelling
        .observation_plan(&fields)
        .expect("the addressability fields resolve");
    let units: Vec<&str> = plan
        .field_units()
        .iter()
        .map(|unit| unit.symbol())
        .collect();
    assert_eq!(units[0], "count");
    assert!(units[1..].iter().all(|unit| *unit == "bool"));

    assert!(
        dwelling
            .update_hvac_controller(
                &addressable,
                hares_types::HvacControllerUpdate {
                    remote_dr_addressable: Some(true),
                    ..Default::default()
                },
            )
            .expect("the addressable update applies")
    );
    assert!(
        dwelling
            .update_hvac_controller(
                &not_addressable,
                hares_types::HvacControllerUpdate {
                    remote_dr_addressable: Some(false),
                    ..Default::default()
                },
            )
            .expect("the not-addressable update applies")
    );

    let mut live = vec![0.0_f64; fields.len()];
    dwelling
        .observe_into(&plan, &mut live)
        .expect("the live read succeeds");
    let snapshot_telemetry = dwelling.telemetry().expect("telemetry builds");
    let snapshot = snapshot_telemetry
        .to_observation_vec(&fields.iter().map(String::as_str).collect::<Vec<_>>())
        .expect("the snapshot read succeeds");
    for (live_value, snapshot_value) in live.iter().zip(&snapshot) {
        assert_eq!(
            live_value.to_bits(),
            snapshot_value.to_bits(),
            "the live and snapshot addressability channels match on bits"
        );
    }
    let field_position = |name: &str| {
        1 + names
            .iter()
            .position(|candidate| candidate == name)
            .expect("the named equipment has a position")
    };
    assert_eq!(live[0], 0.0, "no skipped broadcast ran this step");
    assert_eq!(live[field_position(&addressable)], 1.0);
    assert_eq!(live[field_position(&not_addressable)], 0.0);
    assert!(live[field_position(&non_hvac)].is_nan());
    for name in &hvac_names[2..] {
        let position = names
            .iter()
            .position(|candidate| candidate == name)
            .expect("the HVAC unit has a position");
        assert!(
            live[1 + position].is_nan(),
            "{name}: unspecified HVAC addressability is NaN"
        );
    }
}
