//! Batch stepping tests: `step_batch_into`, per-home voltage vectors, and
//! output buffers.

use super::*;
use hares_equipment::protocol_bridge::{ProtocolBridge, ProtocolBridgeConfig};
use hares_equipment::{Equipment, EquipmentConfig};
use hares_types::UsageGroup;

/// The plug load every batch test scales: the home's largest controllable
/// electric draw, so a fraction the batch applies moves the meter visibly.
const SCALED_LOAD: &str = "MELs";

/// A second plug load whose own power channel proves multi-equipment rows
/// apply every signal, not only the first.
const SECOND_SCALED_LOAD: &str = "TV";

/// One equipment's one-column action plan.
fn single_column_plan(
    equipment: &str,
    signal_type: &str,
    field: &str,
    bounds: (f64, f64),
) -> ActionPlan {
    ActionPlan::compile(
        &[(equipment.to_string(), field.to_string())],
        &HashMap::from([(equipment.to_string(), signal_type.to_string())]),
        &[bounds],
    )
    .expect("the one-column plan compiles")
}

/// The scaled load's fraction column.
fn load_fraction_plan() -> ActionPlan {
    single_column_plan(SCALED_LOAD, "LoadFraction", "fraction", (0.0, 1.0))
}

/// Two plain sample homes on the shared inputs, built with `n_threads`
/// workers: the roster every batch-stepping test steps.
fn plain_homes(dir: &Path, n_threads: usize) -> SteppableFleet {
    write_fleet_inputs(dir);
    let homes = (0..2)
        .map(|index| roster_home(dir, fixture_hpxml_path(), index as i64 + 1, None))
        .collect();
    let (fleet, build_errors) =
        SteppableFleet::from_configs(homes, n_threads).expect("both sample homes build");
    assert!(
        build_errors.is_empty(),
        "both sample homes build: {build_errors:?}"
    );
    fleet
}

/// The meter's total electric power: the one field the power witnesses
/// read, so a row's first slot is the home's draw.
fn power_fields() -> Vec<String> {
    vec!["total_power_w".to_string()]
}

/// The fields the batch tests read: the meter, the zone temperature, the
/// heating setpoint and the second controlled load of the plain sample home.
fn batch_fields() -> Vec<String> {
    [
        "total_power_w",
        "zone_temp[Indoor]",
        "setpoint_heat[Indoor]",
        "equipment_power[TV]",
    ]
    .iter()
    .map(|field| (*field).to_string())
    .collect()
}

/// Asserts two rows carry the same values bit for bit, NaN to NaN.
fn assert_rows_bitwise_equal(actual: &[f64], expected: &[f64], label: &str) {
    assert_eq!(actual.len(), expected.len(), "{label}: row width");
    for (slot, (a, b)) in actual.iter().zip(expected).enumerate() {
        assert!(
            a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()),
            "{label}: slot {slot} differs: {a} vs {b}"
        );
    }
}

/// One home's total electric power through a compiled fleet layout.
fn total_power_w(fleet: &SteppableFleet, plan: &FleetObservationPlan, index: usize) -> f64 {
    let mut row = vec![f64::NAN; plan.batch().n_fields()];
    fleet.dwellings[index]
        .observe_into(&plan.batch().dwelling_plans()[index], &mut row)
        .expect("the home observes");
    row[0]
}

/// The batch path is the scalar path: two identical fleets, one stepped
/// through `step_batch_into` with a per-home voltage vector and one action
/// row matrix, the other through `set_grid_voltage` and `apply_control` per
/// home plus `step`, write bitwise-identical rows on every step and at every
/// thread count. The action plan names two equipment, so every compiled
/// signal must reach the batch home. The row reaches physics on both legs:
/// the home whose row zeroes the scaled load draws visibly less than its twin.
#[test]
fn step_batch_into_matches_scalar_stepping_bitwise_across_thread_counts() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = batch_fields();
    let measured_steps = 6u64;

    for n_threads in [0usize, 1, 2, 8] {
        let mut batch_fleet = plain_homes(dir.path(), n_threads);
        let mut scalar_fleet = plain_homes(dir.path(), n_threads);
        let action_plan = ActionPlan::compile(
            &[
                (SCALED_LOAD.to_string(), "fraction".to_string()),
                (SECOND_SCALED_LOAD.to_string(), "fraction".to_string()),
            ],
            &HashMap::from([
                (SCALED_LOAD.to_string(), "LoadFraction".to_string()),
                (SECOND_SCALED_LOAD.to_string(), "LoadFraction".to_string()),
            ]),
            &[(0.0, 1.0), (0.0, 1.0)],
        )
        .expect("the two-equipment action plan compiles");
        let observation = batch_fleet
            .observation_plan(&fields)
            .expect("the batch layout compiles");
        let scalar_observation = scalar_fleet
            .observation_plan(&fields)
            .expect("the scalar layout compiles");
        let width = fields.len();
        let mut rows = vec![f64::NAN; batch_fleet.len() * width];
        let mut scratch = BatchStepScratch::default();
        let mut scalar_row = vec![f64::NAN; width];

        for step in 0..measured_steps {
            let step_offset = step as f64;
            let voltages = [1.02 - 0.01 * step_offset, 0.98 + 0.01 * step_offset];
            let fractions = [0.0, 0.25 + 0.05 * step_offset];
            let second_fractions = [0.0, 0.5];
            let actions = [
                fractions[0],
                second_fractions[0],
                fractions[1],
                second_fractions[1],
            ];

            for index in 0..scalar_fleet.len() {
                scalar_fleet
                    .set_grid_voltage(index, voltages[index])
                    .expect("the scalar voltage applies");
                scalar_fleet
                    .apply_control(
                        index,
                        SCALED_LOAD,
                        ControlSignal::LoadFraction {
                            fraction: fractions[index],
                        },
                    )
                    .expect("the scalar load control queues");
                scalar_fleet
                    .apply_control(
                        index,
                        SECOND_SCALED_LOAD,
                        ControlSignal::LoadFraction {
                            fraction: second_fractions[index],
                        },
                    )
                    .expect("the second scalar load control queues");
            }
            let scalar_results = scalar_fleet.step().expect("the scalar leg steps");
            assert!(
                scalar_results.iter().all(Result::is_ok),
                "step {step}: the scalar homes step: {scalar_results:?}"
            );

            batch_fleet
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    Some(&voltages),
                    Some((&action_plan, &actions)),
                    &mut scratch,
                )
                .expect("the batch leg steps");
            assert!(
                scratch.failures().is_empty(),
                "step {step}: no home failed: {:?}",
                scratch.failures()
            );

            for (index, dwelling_plan) in scalar_observation
                .batch()
                .dwelling_plans()
                .iter()
                .enumerate()
            {
                scalar_fleet.dwellings[index]
                    .observe_into(dwelling_plan, &mut scalar_row)
                    .expect("the scalar home observes");
                assert_rows_bitwise_equal(
                    &rows[index * width..(index + 1) * width],
                    &scalar_row,
                    &format!("n_threads={n_threads} step={step} home={index}"),
                );
            }

            let row_of = |index: usize| &rows[index * width..(index + 1) * width];
            assert!(
                row_of(0)[0].is_finite() && row_of(1)[0].is_finite(),
                "step {step}: both homes report their draw: {:?} {:?}",
                row_of(0),
                row_of(1)
            );
            assert!(
                row_of(0)[3] == 0.0 && row_of(1)[3] > 0.0,
                "step {step}: the second load signal reaches both batch homes: {:?} {:?}",
                row_of(0),
                row_of(1)
            );
        }

        // The last step zeroed home 0's scaled load and left home 1's above
        // a quarter of its draw: the row is wired through to physics, not
        // merely compared against a twin that ignored it.
        let zeroed = rows[0];
        let retained = rows[width];
        assert!(
            zeroed < retained * 0.9,
            "n_threads={n_threads}: the zeroed-load home draws less than its twin \
             ({zeroed} vs {retained})"
        );
        assert_eq!(batch_fleet.current_step(), measured_steps);
        assert_eq!(scalar_fleet.current_step(), measured_steps);
    }
}

/// One step fills every offered output, each from the same post-step state:
/// a meter plan, a diagnostic plan and a zero-field plan whose buffer is
/// empty, alongside an action plan with no columns, which names no control
/// and so queues nothing. The mixed roster's absent channels keep their
/// declared placeholders.
#[test]
fn step_batch_into_fills_several_outputs_and_accepts_empty_shapes() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = mixed_roster_fleet(dir.path());
    let meter_fields: Vec<String> = ["total_power_w", "equipment_power[Battery]", "battery_soc"]
        .iter()
        .map(|field| (*field).to_string())
        .collect();
    let diagnostic_fields = vec!["zone_temp[Indoor]".to_string()];
    let meter = fleet
        .observation_plan(&meter_fields)
        .expect("the meter layout resolves over the mixed roster");
    let diagnostic = fleet
        .observation_plan(&diagnostic_fields)
        .expect("the diagnostic layout resolves");
    let empty = fleet
        .observation_plan(&[])
        .expect("a zero-field layout compiles");
    let no_columns =
        ActionPlan::compile(&[], &HashMap::new(), &[]).expect("a zero-column action plan compiles");

    let mut meter_rows = vec![f64::NAN; fleet.len() * meter_fields.len()];
    let mut diagnostic_rows = vec![f64::NAN; fleet.len() * diagnostic_fields.len()];
    let mut empty_rows: Vec<f64> = Vec::new();
    let mut scratch = BatchStepScratch::default();
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &meter,
                    out: &mut meter_rows,
                },
                BatchOutput {
                    plan: &diagnostic,
                    out: &mut diagnostic_rows,
                },
                BatchOutput {
                    plan: &empty,
                    out: &mut empty_rows,
                },
            ],
            None,
            Some((&no_columns, &[])),
            &mut scratch,
        )
        .expect("a step with no voltages and no action columns runs");

    assert!(
        scratch.failures().is_empty(),
        "no home failed: {:?}",
        scratch.failures()
    );
    assert!(empty_rows.is_empty(), "a zero-field output holds no slot");
    assert_eq!(fleet.current_step(), 1);

    assert_eq!(
        meter_rows[1], 0.0,
        "the plain home's absent battery power carries no flow"
    );
    assert!(
        meter_rows[2].is_nan(),
        "the plain home's absent battery SoC is unknown, got {}",
        meter_rows[2]
    );
    let battery_home = meter_fields.len();
    assert!(
        meter_rows[battery_home].is_finite() && meter_rows[battery_home] > 0.0,
        "the battery home reads its meter, got {}",
        meter_rows[battery_home]
    );
    assert!(
        meter_rows[battery_home + 1].is_finite(),
        "the battery home reads its battery power, got {}",
        meter_rows[battery_home + 1]
    );
    assert!(
        (0.0..=1.0).contains(&meter_rows[battery_home + 2]),
        "the battery home reports its SoC, got {}",
        meter_rows[battery_home + 2]
    );
    for (index, row) in diagnostic_rows
        .chunks_exact(diagnostic_fields.len())
        .enumerate()
    {
        assert!(
            row[0].is_finite(),
            "home {index} reports its zone temperature, got {}",
            row[0]
        );
    }
}

/// A per-home voltage vector reaches the homes: the sample home's ZIP loads
/// draw less at 0.95 pu than at 1.05 pu, and one home's vector entry never
/// lands on its neighbour.
#[test]
fn set_grid_voltages_applies_one_voltage_per_home() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = power_fields();
    let mut low = plain_homes(dir.path(), 0);
    let mut split = plain_homes(dir.path(), 0);
    for fleet in [&mut low, &mut split] {
        fleet.step().expect("the first step");
    }
    let low_plan = low.observation_plan(&fields).expect("the meter layout");
    let split_plan = split.observation_plan(&fields).expect("the meter layout");

    for _ in 0..2 {
        low.set_grid_voltages(&[0.95, 0.95])
            .expect("an in-band vector applies");
        split
            .set_grid_voltages(&[0.95, 1.05])
            .expect("an in-band vector applies");
        low.step().expect("the low-voltage home steps");
        split.step().expect("the split-voltage homes step");
    }

    let both_low = total_power_w(&low, &low_plan, 0);
    let low_home = total_power_w(&split, &split_plan, 0);
    let high_home = total_power_w(&split, &split_plan, 1);
    assert!(
        high_home > low_home,
        "the 1.05 pu home draws more than the 0.95 pu home ({high_home} vs {low_home})"
    );
    assert_eq!(
        both_low, low_home,
        "a home's draw depends on its own vector entry alone"
    );
}

/// A voltage vector that is the wrong length or names a value outside the
/// engine's override band is refused before any dwelling is mutated.
#[test]
fn set_grid_voltages_refuses_a_bad_vector_without_mutating_a_dwelling() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    fleet.step().expect("one step");
    let before = checkpoints(&fleet);

    let err = fleet
        .set_grid_voltages(&[1.0])
        .expect_err("a short vector is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchVoltageLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    // The late invalid value is the second home's: the first home's valid
    // entry must not land.
    let err = fleet
        .set_grid_voltages(&[1.0, f64::NAN])
        .expect_err("a non-finite value is refused");
    assert!(
        matches!(err, FleetError::InvalidGridVoltage { index: 1, .. }),
        "got: {err:?}"
    );

    let err = fleet
        .set_grid_voltages(&[1.0, 1.75])
        .expect_err("an out-of-band value is refused");
    assert!(
        matches!(err, FleetError::InvalidGridVoltage { index: 1, .. }),
        "got: {err:?}"
    );

    assert_eq!(
        checkpoints(&fleet),
        before,
        "a refused vector leaves every dwelling as it was"
    );
    assert_eq!(fleet.current_step(), 1, "a refused vector steps nothing");
}

/// A step whose buffers, row lengths or plan identity do not fit the roster
/// is refused before anything changes: no dwelling, no step counter and no
/// output buffer moves.
#[test]
fn step_batch_into_refuses_bad_shapes_without_touching_anything() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    fleet.step().expect("one step");
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let other = plain_homes(dir.path(), 0);
    let foreign = other.observation_plan(&fields).expect("the other layout");
    let action_plan = load_fraction_plan();
    let sentinel = 0.25;
    let mut rows = vec![sentinel; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);
    let step_before = fleet.current_step();

    let mut short = vec![sentinel; (fleet.len() - 1) * width];
    let err = fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &observation,
                    out: &mut short,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect_err("a short second output buffer is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchOutputLength {
                observation_index: 1,
                got,
                ..
            } if got == (fleet.len() - 1) * width
        ),
        "got: {err:?}"
    );
    assert!(short.iter().all(|&slot| slot == sentinel));
    assert!(
        rows.iter().all(|&slot| slot == sentinel),
        "a late output refusal leaves the earlier valid output untouched"
    );

    let mut foreign_rows = vec![sentinel; fleet.len() * width];
    let err = fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &foreign,
                    out: &mut foreign_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect_err("another fleet's second output plan is refused");
    assert!(
        matches!(err, FleetError::PlanFleetMismatch { .. }),
        "got: {err:?}"
    );
    assert!(rows.iter().all(|&slot| slot == sentinel));
    assert!(foreign_rows.iter().all(|&slot| slot == sentinel));

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[1.0]),
            None,
            &mut scratch,
        )
        .expect_err("a short voltage vector is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchVoltageLength {
                expected: 2,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&action_plan, &[1.0])),
            &mut scratch,
        )
        .expect_err("a short action matrix is refused");
    assert!(
        matches!(
            err,
            FleetError::BatchActionLength {
                dwellings: 2,
                width: 1,
                got: 1
            }
        ),
        "got: {err:?}"
    );

    assert!(
        rows.iter().all(|&slot| slot == sentinel),
        "a refused step writes no output slot"
    );
    assert_eq!(
        checkpoints(&fleet),
        before,
        "a refused step mutates no dwelling"
    );
    assert_eq!(
        fleet.current_step(),
        step_before,
        "a refused step counts none"
    );

    // Finished: the same refusal, with the buffers still untouched.
    while !fleet.is_finished() {
        fleet
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                }],
                None,
                None,
                &mut scratch,
            )
            .expect("the fleet steps to its end");
    }
    rows.fill(sentinel);
    let finished_before = checkpoints(&fleet);
    let finished_step = fleet.current_step();
    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect_err("a step past the configured end is refused");
    assert!(
        matches!(err, FleetError::AlreadyFinished { .. }),
        "got: {err:?}"
    );
    assert!(rows.iter().all(|&slot| slot == sentinel));
    assert_eq!(
        checkpoints(&fleet),
        finished_before,
        "a finished-fleet refusal mutates no dwelling"
    );
    assert_eq!(
        fleet.current_step(),
        finished_step,
        "a finished-fleet refusal advances no step"
    );
}

/// A step whose voltages or action rows carry a late fault is refused whole:
/// the valid entries before the faulty one never land on a dwelling, and no
/// output slot is written.
#[test]
fn step_batch_into_refuses_bad_values_without_touching_anything() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    fleet.step().expect("one step");
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let action_plan = load_fraction_plan();
    let sentinel = 0.25;
    let mut rows = vec![sentinel; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);
    let step_before = fleet.current_step();

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[1.0, 1.75]),
            None,
            &mut scratch,
        )
        .expect_err("the last home's voltage is outside the band");
    assert!(
        matches!(err, FleetError::InvalidGridVoltage { index: 1, .. }),
        "got: {err:?}"
    );

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[0.95, 1.05]),
            Some((&action_plan, &[1.0, f64::NAN])),
            &mut scratch,
        )
        .expect_err("the last home's action value is not finite");
    assert!(
        matches!(
            &err,
            FleetError::ActionRowRejected {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );
    assert!(err.to_string().contains("not finite"), "{err}");

    let missing_equipment =
        single_column_plan("No Such Load", "LoadFraction", "fraction", (0.0, 1.0));
    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&missing_equipment, &[1.0, 1.0])),
            &mut scratch,
        )
        .expect_err("a row naming an equipment the homes do not carry fails closed");
    assert!(
        matches!(
            &err,
            FleetError::ActionRowRejected {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "got: {err:?}"
    );
    assert!(err.to_string().contains("not found"), "{err}");

    // A row whose deadband bounds sit outside the target's thermostat band
    // is refused at Phase 1, naming the target and the band.
    let thermostat = thermostat_name(&fleet, 0);
    let narrow_band = fleet.dwellings[0]
        .band_range_of(&thermostat)
        .expect("the thermostat resolves")
        .expect("the thermostat holds a switching band");
    let deadband_plan = ActionPlan::compile(
        &[
            (thermostat.clone(), "heating_setpoint_c".to_string()),
            (thermostat.clone(), "deadband_c".to_string()),
        ],
        &HashMap::from([(thermostat, "ThermalSetpoint".to_string())]),
        &[(15.0, 25.0), (0.0, narrow_band.1)],
    )
    .expect("the deadband plan compiles");
    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&deadband_plan, &[21.0, 1.0, 21.0, 1.0])),
            &mut scratch,
        )
        .expect_err("the deadband's bounds exceed the thermostat's band");
    assert!(
        err.to_string().contains("band range of its thermostat"),
        "{err}"
    );

    assert!(
        rows.iter().all(|&slot| slot == sentinel),
        "a refused step writes no output slot"
    );
    assert_eq!(
        checkpoints(&fleet),
        before,
        "a refused step mutates no dwelling"
    );
    assert_eq!(
        fleet.current_step(),
        step_before,
        "a refused step counts none"
    );
}

/// A fleet whose health policy counts clamped actions refuses a batch action
/// row, because the row's clamp count would land through a policy that can
/// end a run part-way through the batch. A step with no action row still
/// runs.
#[test]
fn step_batch_into_refuses_a_fleet_that_limits_clamped_actions() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    write_fleet_inputs(dir.path());
    let mut homes: Vec<DwellingConfig> = (0..2)
        .map(|index| roster_home(dir.path(), fixture_hpxml_path(), index as i64 + 1, None))
        .collect();
    homes[1]
        .settings
        .sim_config
        .health_policy
        .max_clamped_actions = Some(10);
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(homes, 1).expect("both homes build");
    assert!(build_errors.is_empty(), "{build_errors:?}");

    let fields = power_fields();
    let observation = fleet.observation_plan(&fields).expect("the meter layout");
    let action_plan = load_fraction_plan();
    let mut rows = vec![0.25; fleet.len() * observation.batch().n_fields()];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&action_plan, &[1.0, 1.0])),
            &mut scratch,
        )
        .expect_err("a clamping health policy refuses batch action rows");
    assert!(
        matches!(
            err,
            FleetError::BatchClampedActionLimit {
                index: 1,
                bldg_id: 2
            }
        ),
        "got: {err:?}"
    );
    assert!(rows.iter().all(|&slot| slot == 0.25));
    assert_eq!(checkpoints(&fleet), before, "the refusal mutates nothing");

    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("a step with no action row runs on the same fleet");
    assert!(scratch.failures().is_empty());
    assert!(rows.iter().all(|value| value.is_finite()));
}

/// A home whose step fails is isolated: its rows are NaN, never the previous
/// step's values, the failure names the home and no output, and its healthy
/// siblings observe normally.
#[cfg(debug_assertions)]
#[test]
fn step_batch_into_isolates_a_failing_step() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("the first step runs");

    fleet.dwellings[1].set_thermal_invariant_failure_for_test();
    let mut rows = vec![0.5; fleet.len() * width];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("one home's step error is per-home");

    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert_eq!(failure.bldg_id, 2);
    assert!(!failure.skipped, "the step failed, it was not skipped");
    assert_eq!(failure.observation_index, None, "the step phase failed");
    assert!(
        failure.error.contains("invariant violation"),
        "the cause's own message travels: {}",
        failure.error
    );
    assert!(
        rows[width..2 * width].iter().all(|value| value.is_nan()),
        "the failed home's row is NaN, never the previous step's values: {:?}",
        &rows[width..2 * width]
    );
    assert!(
        rows[..width].iter().all(|value| value.is_finite()),
        "the healthy sibling observes normally: {:?}",
        &rows[..width]
    );
    assert_eq!(fleet.current_step(), 2, "the step itself committed");

    // A refused call reports no failure: the scratch's list describes the
    // call the caller just made, never the one before it.
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&[1.0]),
            None,
            &mut scratch,
        )
        .expect_err("a short voltage vector is refused");
    assert!(
        scratch.failures().is_empty(),
        "a refused step recorded no failure: {:?}",
        scratch.failures()
    );
}

/// A home whose step panics is isolated: its rows are NaN, the failure names
/// the panic, the home is marked permanently failed and every later step
/// reports it as skipped.
#[cfg(debug_assertions)]
#[test]
fn step_batch_into_isolates_a_panicking_step_and_skips_it_after() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    let fields = batch_fields();
    let width = fields.len();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; fleet.len() * width];
    let mut scratch = BatchStepScratch::default();
    fleet.dwellings[1].set_test_panic();
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("one home's panic is per-home");
    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert!(!failure.skipped);
    assert_eq!(failure.observation_index, None);
    assert!(
        failure.error.contains("test-induced panic"),
        "{}",
        failure.error
    );
    assert!(rows[width..2 * width].iter().all(|value| value.is_nan()));
    assert!(rows[..width].iter().all(|value| value.is_finite()));
    assert!(fleet.dwellings[1].failed, "the panic ends the home's run");

    // Inputs still validate for the failed home, but neither its voltage nor
    // its action row applies. Its healthy sibling steps with its own inputs.
    let failed_before = checkpoints(&fleet);
    let action_plan = load_fraction_plan();
    let voltages = [0.95, 1.05];
    let fractions = [0.0, 0.0];
    let mut rows = vec![0.5; fleet.len() * width];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            Some(&voltages),
            Some((&action_plan, &fractions)),
            &mut scratch,
        )
        .expect("the next step runs for the healthy home");
    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert!(failure.skipped, "the failed home is skipped, not resteped");
    assert_eq!(failure.observation_index, None);
    assert!(
        rows[width..2 * width].iter().all(|value| value.is_nan()),
        "a skipped home's row is NaN"
    );
    assert_eq!(
        checkpoints(&fleet)[1],
        failed_before[1],
        "a failed home's validated inputs never mutate its state"
    );
}

/// An actor that publishes one telemetry channel while its switch is on: a
/// plan compiled while it published meets a channel nothing publishes any
/// more when the switch is off, the observation read's documented
/// frozen-plan fault.
struct ToggledChannelActor {
    publishing: Arc<AtomicBool>,
    telemetry: Telemetry,
}

impl ToggledChannelActor {
    const NAME: &str = "batch_step_toggle";
    const COLUMN: &str = "value";
    const FILTER: &str = "batch_step_toggle.value";

    const OUTPUT_VARIABLES: &'static [TelemetryField] = &[TelemetryField::full(
        Self::COLUMN,
        Unit::Dimensionless,
        VariableKind::Quantity {
            across_homes: AcrossHomes::Mean,
        },
        Aggregation::Last,
        Sampling::InstantAtEnd,
        "the toggled channel's value",
    )];

    fn new(publishing: Arc<AtomicBool>) -> Self {
        Self {
            publishing,
            telemetry: Telemetry::from_fields(Self::OUTPUT_VARIABLES),
        }
    }
}

impl Actor for ToggledChannelActor {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn output_variables(&self) -> &[TelemetryField] {
        Self::OUTPUT_VARIABLES
    }

    fn telemetry(&self) -> Option<&Telemetry> {
        self.publishing
            .load(Ordering::Relaxed)
            .then_some(&self.telemetry)
    }

    fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {}
}

/// A fleet of two plain homes, each publishing the toggled channel, and one
/// switch per home for its test to flip.
fn toggled_channel_fleet(dir: &Path) -> (SteppableFleet, Vec<Arc<AtomicBool>>) {
    let mut fleet = plain_homes(dir, 1);
    let mut switches = Vec::with_capacity(fleet.len());
    for dwelling in &mut fleet.dwellings {
        let publishing = Arc::new(AtomicBool::new(true));
        dwelling
            .add_actor(Box::new(ToggledChannelActor::new(Arc::clone(&publishing))))
            .expect("the toggled channel registers");
        switches.push(publishing);
    }
    (fleet, switches)
}

/// Turns every home's toggled channel on or off.
fn set_every_channel(switches: &[Arc<AtomicBool>], publishing_on: bool) {
    for switch in switches {
        switch.store(publishing_on, Ordering::Relaxed);
    }
}

/// An observation read that fails is isolated per output: the failing
/// output's rows are NaN, the healthy output's rows are the step's real
/// values, and every failure names the output index it belongs to.
#[test]
fn step_batch_into_fills_a_failed_observation_with_nan_and_names_the_output() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let (mut fleet, switches) = toggled_channel_fleet(dir.path());
    let toggled = fleet
        .observation_plan(&[ToggledChannelActor::FILTER.to_string()])
        .expect("every home publishes the channel");
    let meter = fleet
        .observation_plan(&power_fields())
        .expect("the meter layout resolves");
    let mut toggled_rows = vec![f64::NAN; fleet.len()];
    let mut second_toggled_rows = vec![f64::NAN; fleet.len()];
    let mut meter_rows = vec![f64::NAN; fleet.len()];
    let mut scratch = BatchStepScratch::default();

    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &meter,
                    out: &mut meter_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut toggled_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut second_toggled_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("the publishing actor's channel reads");
    assert!(scratch.failures().is_empty(), "{:?}", scratch.failures());
    assert!(toggled_rows.iter().all(|value| value.is_finite()));
    assert!(second_toggled_rows.iter().all(|value| value.is_finite()));

    set_every_channel(&switches, false);
    toggled_rows.fill(0.5);
    second_toggled_rows.fill(0.5);
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &meter,
                    out: &mut meter_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut toggled_rows,
                },
                BatchOutput {
                    plan: &toggled,
                    out: &mut second_toggled_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("an observation failure is per-home");

    assert_eq!(
        scratch.failures().len(),
        fleet.len() * 2,
        "every home's toggled-channel reads failed: {:?}",
        scratch.failures()
    );
    for (index, failure) in scratch.failures().iter().enumerate() {
        assert_eq!(failure.dwelling_index, index / 2);
        assert_eq!(failure.observation_index, Some(1 + index % 2));
        assert!(!failure.skipped);
        assert!(
            failure.error.contains(ToggledChannelActor::FILTER),
            "the cause names the vanished channel: {}",
            failure.error
        );
    }
    assert!(
        toggled_rows.iter().all(|value| value.is_nan()),
        "the first failed output's rows are NaN, never stale: {toggled_rows:?}"
    );
    assert!(
        second_toggled_rows.iter().all(|value| value.is_nan()),
        "the second failed output's rows are NaN, never stale: {second_toggled_rows:?}"
    );
    assert!(
        meter_rows.iter().all(|value| value.is_finite()),
        "the healthy output still carries the step's values: {meter_rows:?}"
    );
}

/// An observation read that panics is isolated per home: the panicking
/// home's rows are NaN, it is marked permanently failed and every later step
/// reports it as skipped, while the healthy home keeps observing.
#[cfg(debug_assertions)]
#[test]
fn step_batch_into_isolates_a_panicking_observation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = plain_homes(dir.path(), 1);
    let fields = power_fields();
    let observation = fleet
        .observation_plan(&fields)
        .expect("the meter layout resolves");
    let diagnostic = fleet
        .observation_plan(&["zone_temp[Indoor]".to_string()])
        .expect("the diagnostic layout resolves");
    let mut rows = vec![f64::NAN; fleet.len()];
    let mut diagnostic_rows = vec![f64::NAN; fleet.len()];
    let mut scratch = BatchStepScratch::default();
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &diagnostic,
                    out: &mut diagnostic_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("the first step runs");

    fleet.dwellings[1].set_test_observe_panic();
    let mut rows = vec![0.5; fleet.len()];
    diagnostic_rows.fill(0.5);
    fleet
        .step_batch_into(
            &mut [
                BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                },
                BatchOutput {
                    plan: &diagnostic,
                    out: &mut diagnostic_rows,
                },
            ],
            None,
            None,
            &mut scratch,
        )
        .expect("one home's observation panic is per-home");

    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    let failure = &scratch.failures()[0];
    assert_eq!(failure.dwelling_index, 1);
    assert_eq!(failure.bldg_id, 2);
    assert_eq!(
        failure.observation_index,
        Some(0),
        "the failure names the output whose read panicked"
    );
    assert!(!failure.skipped);
    assert!(
        failure
            .error
            .contains("test-induced panic in Dwelling::observe_into()"),
        "the panic payload travels: {}",
        failure.error
    );
    assert!(
        rows[1].is_nan(),
        "the panicked home's row is NaN, never stale, got {}",
        rows[1]
    );
    assert!(
        rows[0].is_finite(),
        "the healthy home observed, got {}",
        rows[0]
    );
    assert!(
        diagnostic_rows[1].is_nan(),
        "the panic marks every later output of the failed home NaN, got {}",
        diagnostic_rows[1]
    );
    assert!(
        diagnostic_rows[0].is_finite(),
        "the healthy home's later output still observes, got {}",
        diagnostic_rows[0]
    );
    assert!(fleet.dwellings[1].failed, "the panic ends the home's run");
    assert!(!fleet.dwellings[0].failed);

    // The failed home is skipped on every later step, its row still NaN.
    let mut rows = vec![0.5; fleet.len()];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            None,
            &mut scratch,
        )
        .expect("the next step runs for the healthy home");
    assert_eq!(scratch.failures().len(), 1, "{:?}", scratch.failures());
    assert!(scratch.failures()[0].skipped);
    assert_eq!(scratch.failures()[0].observation_index, None);
    assert!(rows[1].is_nan());
    assert!(rows[0].is_finite());
}

/// `step_batch_into`'s own machinery allocates nothing per home once its
/// buffers are warm: a fleet stepped through the batch path costs exactly what
/// the same fleet costs through `step_into` alone, at the same step indices,
/// so neither the atomic pre-checks, the per-home application nor the
/// observation pass adds an allocation.
///
/// With no fleet step pool, an outer one-worker Rayon pool runs every parallel
/// pass on the worker whose per-thread allocation count the windows read. The
/// plain leg's window is asserted non-zero, which proves the measurement sees
/// the step path's own allocations rather than nothing.
#[test]
fn step_batch_into_adds_no_allocation_beyond_the_step_itself() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = batch_fields();
    let width = fields.len();
    let measured_steps = 4;

    let mut plain = plain_homes(dir.path(), 0);
    let mut batched = plain_homes(dir.path(), 0);
    let observation = batched.observation_plan(&fields).expect("the layout");
    let action_plan = load_fraction_plan();
    let voltages = [1.0, 1.0];
    let fractions = [0.0, 1.0];
    let mut rows = vec![f64::NAN; batched.len() * width];
    let mut scratch = BatchStepScratch::default();
    let mut results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();

    let measurement_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("the one-worker measurement pool builds");
    measurement_pool.install(|| {
        // The first step pays every first-ever allocation on both legs, and a
        // caller offering a fresh voltage vector pays each home's first override
        // record once, before the measured window.
        plain.step_into(&mut results).expect("the plain first step");
        batched
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                }],
                Some(&voltages),
                Some((&action_plan, &fractions)),
                &mut scratch,
            )
            .expect("the batch first step");
        plain
            .set_grid_voltages(&voltages)
            .expect("the plain voltages apply");
        batched
            .set_grid_voltages(&voltages)
            .expect("the batch voltages apply");

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the fleet test binary installs the counting allocator");
        for _ in 0..measured_steps {
            plain.step_into(&mut results).expect("the plain steps run");
        }
        let after_plain = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        for _ in 0..measured_steps {
            batched
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    Some(&voltages),
                    Some((&action_plan, &fractions)),
                    &mut scratch,
                )
                .expect("the batch steps run");
        }
        let after_batch = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");

        let plain_allocations = after_plain - before;
        let batch_allocations = after_batch - after_plain;
        assert!(
            plain_allocations > 0,
            "the plain leg's window must see the step path's own allocations, otherwise this \
             witness measures nothing"
        );
        assert_eq!(
            batch_allocations, plain_allocations,
            "the batch path allocated {batch_allocations} times over {measured_steps} steps against \
             the plain step path's {plain_allocations}: the pre-checks, the per-home application and \
             the observation pass must add nothing per home"
        );

        // `set_grid_voltages` itself allocates nothing once each home has
        // recorded its first external-input override.
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        for _ in 0..measured_steps {
            batched
                .set_grid_voltages(&voltages)
                .expect("the voltages apply");
        }
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        assert_eq!(
            after - before,
            0,
            "a per-home voltage vector allocates nothing once warm"
        );
    });
}

/// `ActionPlan` `ReactiveSetpoint` + discrete `release` flows through
/// `SteppableFleet::step_batch_into`: `release = 0.0` commands the external
/// reactive setpoint, non-`{0, 1}` release fails closed atomically with zero
/// mutation, and `release = 1.0` emits `ReactiveModeRelease` so the battery
/// returns to its autonomous Volt-VAR response.
#[test]
fn batch_reactive_setpoint_release_overrides_and_returns_to_volt_var_and_fails_closed() {
    let _guard = exclusive();
    let mut fleet = super::snapshot::build_der_fleet(2);
    let plan = ActionPlan::compile(
        &[
            ("Battery".to_string(), "var".to_string()),
            ("Battery".to_string(), "release".to_string()),
        ],
        &HashMap::from([("Battery".to_string(), "ReactiveSetpoint".to_string())]),
        &[(-5000.0, 5000.0), (0.0, 1.0)],
    )
    .expect("ReactiveSetpoint + release plan compiles");
    let obs_plan = fleet
        .observation_plan(&["reactive_power_var".to_string()])
        .expect("observation plan compiles");
    let mut out = vec![0.0; 2];
    let mut scratch = BatchStepScratch::default();
    let over_voltage = [1.08, 1.08];

    // Step 1: release = 0.0 latches an external reactive override (-1500 var
    // injection) on home 0 and +1000 var absorption on home 1.
    let override_actions = [-1500.0, 0.0, 1000.0, 0.0];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &obs_plan,
                out: &mut out,
            }],
            Some(&over_voltage),
            Some((&plan, &override_actions)),
            &mut scratch,
        )
        .expect("external reactive override batch step succeeds");
    assert!(scratch.failures().is_empty());
    assert_eq!(fleet.current_step(), 1);
    let q0_override = fleet.dwellings[0]
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("Battery installed")
        .core_output()
        .flows
        .reactive_power_var
        .expect("home 0 Battery reactive power reported");
    let q1_override = fleet.dwellings[1]
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("Battery installed")
        .core_output()
        .flows
        .reactive_power_var
        .expect("home 1 Battery reactive power reported");
    assert!(
        (q0_override - (-1500.0)).abs() < 1e-6,
        "home 0 external reactive setpoint applied: {q0_override}"
    );
    assert!(
        (q1_override - 1000.0).abs() < 1e-6,
        "home 1 external reactive setpoint applied: {q1_override}"
    );

    // Invalid discrete release values fail closed before mutating any home
    // or output slot.
    let out_before = out.clone();
    for bad_release in [0.5, 2.0, -1.0, f64::NAN] {
        let bad_actions = [0.0, 0.0, 0.0, bad_release];
        let err = fleet
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &obs_plan,
                    out: &mut out,
                }],
                Some(&over_voltage),
                Some((&plan, &bad_actions)),
                &mut scratch,
            )
            .expect_err("non-{0,1} release value must fail closed");
        assert!(
            matches!(err, FleetError::ActionRowRejected { index: 1, .. }),
            "bad_release={bad_release}: expected ActionRowRejected on home 1, got {err:?}"
        );
        assert_eq!(fleet.current_step(), 1, "clock unchanged after refusal");
        assert_eq!(out, out_before, "output buffer unchanged after refusal");
    }

    // Step 2: release = 1.0 on home 0 emits ReactiveModeRelease and returns
    // home 0's battery to autonomous Cat B Volt-VAR (+0.44 * 7000 = +3080 var
    // absorbing at V = 1.08 pu), while home 1 keeps its external +1000 var.
    let release_actions = [0.0, 1.0, 1000.0, 0.0];
    fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &obs_plan,
                out: &mut out,
            }],
            Some(&over_voltage),
            Some((&plan, &release_actions)),
            &mut scratch,
        )
        .expect("reactive release batch step succeeds");
    assert!(scratch.failures().is_empty());
    assert_eq!(fleet.current_step(), 2);
    let q0_released = fleet.dwellings[0]
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("Battery installed")
        .core_output()
        .flows
        .reactive_power_var
        .expect("home 0 Battery reactive power reported");
    let q1_held = fleet.dwellings[1]
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Battery")
        .expect("Battery installed")
        .core_output()
        .flows
        .reactive_power_var
        .expect("home 1 Battery reactive power reported");
    let expected_vv_var = 0.44 * 7000.0;
    assert!(
        (q0_released - expected_vv_var).abs() < 1e-6,
        "home 0 released to autonomous Volt-VAR ({expected_vv_var} var), got {q0_released}"
    );
    assert!(
        (q1_held - 1000.0).abs() < 1e-6,
        "home 1 stayed on external reactive override (1000 var), got {q1_held}"
    );
}

/// A two-home heterogeneous fleet: the plain sample home beside the
/// multiple-water-heater sample (which carries all five water-heater models,
/// including the indirect tank), with a protocol bridge added to the second
/// home so the reserved-group expansion must leave it out.
fn heterogeneous_fleet(dir: &Path, n_threads: usize) -> SteppableFleet {
    write_fleet_inputs(dir);
    let homes = vec![
        roster_home(dir, fixture_hpxml_path(), 1, None),
        roster_home(
            dir,
            sample_fixtures().join("base-dhw-multiple.xml"),
            2,
            None,
        ),
    ];
    let (mut fleet, build_errors) =
        SteppableFleet::from_configs(homes, n_threads).expect("both heterogeneous homes build");
    assert!(
        build_errors.is_empty(),
        "both heterogeneous homes build: {build_errors:?}"
    );
    add_protocol_bridge(&mut fleet.dwellings[1], "Protocol Bridge");
    fleet
}

/// Initializes and registers a protocol bridge on `dwelling`; the bridge
/// belongs to no usage group and refuses `UsageMultiplier`.
fn add_protocol_bridge(dwelling: &mut Dwelling, name: &str) {
    let config = EquipmentConfig::from_typed(
        name.to_string(),
        "ProtocolBridge".to_string(),
        ProtocolBridgeConfig::default(),
    )
    .expect("the bridge config builds");
    let mut bridge = ProtocolBridge::new(config.clone());
    let env = dwelling.latest_env().clone();
    bridge.init(&config, &env).expect("the bridge initializes");
    dwelling
        .add_equipment(Box::new(bridge))
        .expect("the bridge registers");
}

/// The equipment names in `dwelling` belonging to `group`, sorted exactly as
/// [`hares_core::ActionPlan`] expands a reserved group target.
fn sorted_group_names(dwelling: &Dwelling, group: UsageGroup) -> Vec<String> {
    let mut names: Vec<String> = dwelling
        .equipment()
        .iter()
        .filter(|equipment| equipment.usage_group() == Some(group))
        .map(|equipment| equipment.descriptor().name.clone())
        .collect();
    names.sort_unstable();
    names
}

/// Applies one five-column reserved-target row through direct dwelling calls
/// in the plan's sorted-target order, independent of `ActionPlan` expansion.
fn apply_reserved_row_scalar(
    dwelling: &mut Dwelling,
    plug: f64,
    appliances: f64,
    water_heaters: f64,
    occupancy: f64,
    natural_ventilation: f64,
) {
    for (group, multiplier) in [
        (UsageGroup::Appliances, appliances),
        (UsageGroup::PlugLoads, plug),
        (UsageGroup::WaterHeaters, water_heaters),
    ] {
        // Preserve the plan's sorted target order relative to the dwelling
        // setters: @appliances, @natural_ventilation, @occupancy, @plug_loads,
        // @water_heaters.
        if group == UsageGroup::PlugLoads {
            dwelling
                .set_natural_ventilation_open_fraction_override(
                    (natural_ventilation != hares_core::action_plan::NAT_VENT_RELEASE)
                        .then_some(natural_ventilation),
                )
                .expect("the scalar override sets");
            dwelling
                .set_occupancy_multiplier(occupancy)
                .expect("the scalar occupancy multiplier sets");
        }
        for name in sorted_group_names(dwelling, group) {
            dwelling
                .apply_control_validated(&name, ControlSignal::UsageMultiplier { multiplier }, None)
                .expect("the scalar usage multiplier validates");
        }
    }
}

/// The five-column reserved-target plan shared by the parity and allocation
/// tests.
fn five_column_plan() -> ActionPlan {
    ActionPlan::compile(
        &[
            ("@plug_loads".to_string(), "multiplier".to_string()),
            ("@appliances".to_string(), "multiplier".to_string()),
            ("@water_heaters".to_string(), "multiplier".to_string()),
            ("@occupancy".to_string(), "occupancy_multiplier".to_string()),
            (
                "@natural_ventilation".to_string(),
                "open_fraction".to_string(),
            ),
        ],
        &HashMap::from([
            ("@plug_loads".to_string(), "UsageMultiplier".to_string()),
            ("@appliances".to_string(), "UsageMultiplier".to_string()),
            ("@water_heaters".to_string(), "UsageMultiplier".to_string()),
            ("@occupancy".to_string(), "OccupancyMultiplier".to_string()),
            (
                "@natural_ventilation".to_string(),
                "NaturalVentilationOpenFraction".to_string(),
            ),
        ]),
        &[(0.0, 3.0), (0.0, 3.0), (0.0, 3.0), (0.0, 3.0), (-1.0, 1.0)],
    )
    .expect("the five-column plan compiles")
}

/// The reserved five-column matrix reaches heterogeneous homes bitwise
/// identically to scalar application across thread counts, including the
/// indirect tank, the protocol bridge exclusion, release decoding, and the
/// dwelling occupancy and natural-ventilation setters.
#[test]
fn reserved_five_column_matrix_matches_scalar_across_thread_counts() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields: Vec<String> = batch_fields()
        .into_iter()
        .chain(std::iter::once("occupants_present".to_string()))
        .collect();
    let width = fields.len();
    let measured_steps = 4u64;

    for n_threads in [0usize, 1, 2, 8] {
        let mut batch_fleet = heterogeneous_fleet(dir.path(), n_threads);
        let mut scalar_fleet = heterogeneous_fleet(dir.path(), n_threads);
        assert!(
            batch_fleet.dwellings[1]
                .equipment()
                .iter()
                .any(|equipment| equipment.descriptor().name == "Indirect Tank"
                    && equipment.usage_group() == Some(UsageGroup::WaterHeaters)),
            "the multiple-water-heater home carries the indirect tank in the group"
        );
        assert!(
            batch_fleet.dwellings[1]
                .equipment()
                .iter()
                .any(|equipment| equipment.descriptor().name == "Protocol Bridge"
                    && equipment.usage_group().is_none()),
            "the protocol bridge belongs to no usage group"
        );
        let plan = five_column_plan();
        let observation = batch_fleet
            .observation_plan(&fields)
            .expect("the batch layout compiles");
        let scalar_observation = scalar_fleet
            .observation_plan(&fields)
            .expect("the scalar layout compiles");
        let mut rows = vec![f64::NAN; batch_fleet.len() * width];
        let mut scratch = BatchStepScratch::default();
        let mut scalar_row = vec![f64::NAN; width];

        for step in 0..measured_steps {
            let step_offset = step as f64;
            let per_home = [0usize, 1].map(|home| {
                (
                    0.5 + 0.05 * step_offset + 0.1 * home as f64,
                    1.25 + 0.05 * step_offset - 0.1 * home as f64,
                    1.5 + 0.1 * step_offset + 0.05 * home as f64,
                    0.5 + 0.1 * step_offset + 0.2 * home as f64,
                    if (home + step as usize).is_multiple_of(2) {
                        hares_core::action_plan::NAT_VENT_RELEASE
                    } else {
                        0.35 + 0.1 * step_offset
                    },
                )
            });
            let mut actions = Vec::with_capacity(batch_fleet.len() * 5);
            for home in &per_home {
                actions.extend([home.0, home.1, home.2, home.3, home.4]);
            }
            for (index, values) in per_home.iter().enumerate() {
                apply_reserved_row_scalar(
                    &mut scalar_fleet.dwellings[index],
                    values.0,
                    values.1,
                    values.2,
                    values.3,
                    values.4,
                );
            }
            let scalar_results = scalar_fleet.step().expect("the scalar leg steps");
            assert!(
                scalar_results.iter().all(Result::is_ok),
                "step {step}: scalar homes step: {scalar_results:?}"
            );
            batch_fleet
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    None,
                    Some((&plan, &actions)),
                    &mut scratch,
                )
                .expect("the batch leg steps");
            assert!(
                scratch.failures().is_empty(),
                "step {step}: no home failed: {:?}",
                scratch.failures()
            );
            for (index, dwelling_plan) in scalar_observation
                .batch()
                .dwelling_plans()
                .iter()
                .enumerate()
            {
                scalar_fleet.dwellings[index]
                    .observe_into(dwelling_plan, &mut scalar_row)
                    .expect("the scalar home observes");
                assert_rows_bitwise_equal(
                    &rows[index * width..(index + 1) * width],
                    &scalar_row,
                    &format!("n_threads={n_threads} step={step} home={index}"),
                );
            }
        }
        for index in 0..batch_fleet.len() {
            assert_eq!(
                batch_fleet.dwellings[index]
                    .occupancy_multiplier()
                    .to_bits(),
                scalar_fleet.dwellings[index]
                    .occupancy_multiplier()
                    .to_bits(),
                "n_threads={n_threads} home={index} occupancy parity"
            );
            assert_eq!(
                batch_fleet.dwellings[index]
                    .natural_ventilation_open_fraction_override()
                    .map(f64::to_bits),
                scalar_fleet.dwellings[index]
                    .natural_ventilation_open_fraction_override()
                    .map(f64::to_bits),
                "n_threads={n_threads} home={index} override parity"
            );
        }
        assert_eq!(
            checkpoints(&batch_fleet),
            checkpoints(&scalar_fleet),
            "n_threads={n_threads}: every dwelling checkpoint matches the scalar leg"
        );
    }
}

/// The water-heater group expansion reaches every water heater on a
/// heterogeneous home (including the indirect tank) and excludes the
/// protocol bridge, matching direct named application bitwise.
#[test]
fn water_heater_group_expansion_includes_indirect_tank_and_excludes_protocol_bridge() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut batch_fleet = heterogeneous_fleet(dir.path(), 0);
    let mut scalar_fleet = heterogeneous_fleet(dir.path(), 0);
    let plan = single_column_plan(
        "@water_heaters",
        "UsageMultiplier",
        "multiplier",
        (0.0, 3.0),
    );
    let fields = power_fields();
    let observation = batch_fleet.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; batch_fleet.len()];
    let mut scratch = BatchStepScratch::default();

    let multiplier = 2.25;
    for index in 0..scalar_fleet.len() {
        for name in sorted_group_names(&scalar_fleet.dwellings[index], UsageGroup::WaterHeaters) {
            scalar_fleet
                .apply_control(index, &name, ControlSignal::UsageMultiplier { multiplier })
                .expect("the direct water-heater multiplier queues");
        }
    }
    scalar_fleet.step().expect("the scalar leg steps");
    batch_fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[multiplier, multiplier])),
            &mut scratch,
        )
        .expect("the group plan steps the heterogeneous fleet");
    assert!(scratch.failures().is_empty(), "{:?}", scratch.failures());
    assert_eq!(checkpoints(&batch_fleet), checkpoints(&scalar_fleet));

    // An empty group on one home is an explicit no-op while the other home
    // still scales: removing every water heater leaves the batch identical
    // to the scalar leg that applies nothing on the emptied home.
    let dir = tempdir().expect("temp dir");
    let mut emptied_batch = heterogeneous_fleet(dir.path(), 0);
    let mut emptied_scalar = heterogeneous_fleet(dir.path(), 0);
    for fleet in [&mut emptied_batch, &mut emptied_scalar] {
        let removed = fleet.dwellings[0]
            .remove_equipment_by_end_use(&[hares_types::EndUse::WATER_HEATING])
            .expect("the water heaters leave the first home");
        assert!(removed > 0, "the plain home had water heaters to remove");
    }
    let observation = emptied_batch.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; emptied_batch.len()];
    for index in 0..emptied_scalar.len() {
        for name in sorted_group_names(&emptied_scalar.dwellings[index], UsageGroup::WaterHeaters) {
            emptied_scalar
                .apply_control(
                    index,
                    &name,
                    ControlSignal::UsageMultiplier { multiplier: 0.5 },
                )
                .expect("the remaining water heaters queue");
        }
    }
    emptied_scalar.step().expect("the scalar leg steps");
    emptied_batch
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[0.5, 0.5])),
            &mut scratch,
        )
        .expect("an empty matched group is an explicit no-op");
    assert!(scratch.failures().is_empty(), "{:?}", scratch.failures());
    assert_eq!(checkpoints(&emptied_batch), checkpoints(&emptied_scalar));
}

/// A single scratch reused across distinct plans on one fleet never reuses
/// the earlier plan's expanded group membership.
#[test]
fn reused_scratch_invalidates_distinct_plans_by_action_plan_identity() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut reused = heterogeneous_fleet(dir.path(), 0);
    let mut fresh = heterogeneous_fleet(dir.path(), 0);
    let plan_plug = single_column_plan("@plug_loads", "UsageMultiplier", "multiplier", (0.0, 3.0));
    let plan_appliances =
        single_column_plan("@appliances", "UsageMultiplier", "multiplier", (0.0, 3.0));
    assert_ne!(plan_plug.action_plan_id(), plan_appliances.action_plan_id());
    let fields = power_fields();
    let reused_observation = reused.observation_plan(&fields).expect("the layout");
    let fresh_observation = fresh.observation_plan(&fields).expect("the layout");
    let mut reused_rows = vec![f64::NAN; reused.len()];
    let mut fresh_rows = vec![f64::NAN; fresh.len()];
    let mut reused_scratch = BatchStepScratch::default();

    for (plan, multiplier) in [
        (&plan_plug, 2.0_f64),
        (&plan_appliances, 0.5_f64),
        (&plan_plug, 1.25_f64),
    ] {
        let mut fresh_scratch = BatchStepScratch::default();
        reused
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &reused_observation,
                    out: &mut reused_rows,
                }],
                None,
                Some((plan, &[multiplier, multiplier])),
                &mut reused_scratch,
            )
            .expect("the reused-scratch step runs");
        fresh
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &fresh_observation,
                    out: &mut fresh_rows,
                }],
                None,
                Some((plan, &[multiplier, multiplier])),
                &mut fresh_scratch,
            )
            .expect("the fresh-scratch step runs");
        assert_eq!(
            checkpoints(&reused),
            checkpoints(&fresh),
            "plan {} must expand against its own group target",
            plan.action_plan_id()
        );
    }
}

/// One scratch reused across two equal-sized fleets with different rosters
/// and equal local roster epochs never reuses the first fleet's expanded
/// membership; a mid-run roster mutation invalidates the affected home by
/// its `roster_epoch`.
#[test]
fn reused_scratch_isolates_fleets_and_roster_mutations() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let plan = single_column_plan(
        "@water_heaters",
        "UsageMultiplier",
        "multiplier",
        (0.0, 3.0),
    );
    let fields = power_fields();

    // Two equal-sized fleets built from different fixtures: both assemblies
    // end at the same local roster epoch, so only the fleet identity keeps
    // one fleet's expansion from serving the other.
    write_fleet_inputs(dir.path());
    let plain_configs = vec![
        roster_home(dir.path(), fixture_hpxml_path(), 1, None),
        roster_home(dir.path(), fixture_hpxml_path(), 2, None),
    ];
    let multiple_configs = vec![
        roster_home(
            dir.path(),
            sample_fixtures().join("base-dhw-multiple.xml"),
            1,
            None,
        ),
        roster_home(
            dir.path(),
            sample_fixtures().join("base-dhw-multiple.xml"),
            2,
            None,
        ),
    ];
    let build = |configs: Vec<DwellingConfig>| {
        let (fleet, errors) = SteppableFleet::from_configs(configs, 0).expect("the fleet builds");
        assert!(errors.is_empty(), "{errors:?}");
        fleet
    };
    let mut plain = build(plain_configs);
    let mut multiple = build(multiple_configs.clone());
    let mut multiple_twin = build(multiple_configs);
    assert_eq!(
        plain.dwellings[0].roster_epoch(),
        multiple.dwellings[0].roster_epoch(),
        "the two fleets start at the same local roster epoch"
    );

    // Plain fleet first, multiple-water-heater fleet second.
    let plain_observation = plain.observation_plan(&fields).expect("the layout");
    let multiple_observation = multiple.observation_plan(&fields).expect("the layout");
    let multiple_twin_observation = multiple_twin.observation_plan(&fields).expect("the layout");
    let mut rows = vec![f64::NAN; 2];
    let mut scratch = BatchStepScratch::default();
    plain
        .step_batch_into(
            &mut [BatchOutput {
                plan: &plain_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, 2.0])),
            &mut scratch,
        )
        .expect("the plain fleet step runs");
    multiple
        .step_batch_into(
            &mut [BatchOutput {
                plan: &multiple_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, 2.0])),
            &mut scratch,
        )
        .expect("the multiple-water-heater fleet expands its own roster");
    let mut twin_scratch = BatchStepScratch::default();
    multiple_twin
        .step_batch_into(
            &mut [BatchOutput {
                plan: &multiple_twin_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, 2.0])),
            &mut twin_scratch,
        )
        .expect("the fresh-scratch twin step runs");
    assert_eq!(checkpoints(&multiple), checkpoints(&multiple_twin));

    // Multiple-water-heater fleet first, plain fleet second: a stale
    // six-water-heater expansion would reject the plain home's missing
    // equipment instead of serving it.
    let mut scratch = BatchStepScratch::default();
    let multiple_configs_again = vec![
        roster_home(
            dir.path(),
            sample_fixtures().join("base-dhw-multiple.xml"),
            1,
            None,
        ),
        roster_home(
            dir.path(),
            sample_fixtures().join("base-dhw-multiple.xml"),
            2,
            None,
        ),
    ];
    let plain_configs_again = vec![
        roster_home(dir.path(), fixture_hpxml_path(), 1, None),
        roster_home(dir.path(), fixture_hpxml_path(), 2, None),
    ];
    let mut multiple_first = build(multiple_configs_again);
    let mut plain_second = build(plain_configs_again.clone());
    let mut plain_second_twin = build(plain_configs_again);
    let mf_observation = multiple_first.observation_plan(&fields).expect("layout");
    let ps_observation = plain_second.observation_plan(&fields).expect("layout");
    let ps_twin_observation = plain_second_twin.observation_plan(&fields).expect("layout");
    multiple_first
        .step_batch_into(
            &mut [BatchOutput {
                plan: &mf_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, 2.0])),
            &mut scratch,
        )
        .expect("the first fleet expands");
    plain_second
        .step_batch_into(
            &mut [BatchOutput {
                plan: &ps_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, 2.0])),
            &mut scratch,
        )
        .expect("the second fleet expands its own roster");
    let mut ps_twin_scratch = BatchStepScratch::default();
    plain_second_twin
        .step_batch_into(
            &mut [BatchOutput {
                plan: &ps_twin_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, 2.0])),
            &mut ps_twin_scratch,
        )
        .expect("the fresh-scratch plain twin runs");
    assert_eq!(checkpoints(&plain_second), checkpoints(&plain_second_twin));

    // Mid-run roster mutation: after the cache is warm, removing a water
    // heater must invalidate that home's roster epoch so the next row does
    // not check or dispatch to the departed equipment, and the twin that
    // rebuilds from a fresh scratch ends bitwise identical.
    let dir = tempdir().expect("temp dir");
    write_fleet_inputs(dir.path());
    let mutation_configs = || {
        vec![
            roster_home(dir.path(), fixture_hpxml_path(), 1, None),
            roster_home(dir.path(), fixture_hpxml_path(), 2, None),
        ]
    };
    let mut mutated = build(mutation_configs());
    let mut twin = build(mutation_configs());
    let mutated_observation = mutated.observation_plan(&fields).expect("layout");
    let twin_observation = twin.observation_plan(&fields).expect("layout");
    let mut scratch = BatchStepScratch::default();
    mutated
        .step_batch_into(
            &mut [BatchOutput {
                plan: &mutated_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[1.5, 1.5])),
            &mut scratch,
        )
        .expect("the first step warms the cache");
    // Keep the shared scratch on the mutated fleet: switching it to the twin
    // would let fleet-key invalidation mask a broken roster epoch.
    let mut twin_first_scratch = BatchStepScratch::default();
    twin.step_batch_into(
        &mut [BatchOutput {
            plan: &twin_observation,
            out: &mut rows,
        }],
        None,
        Some((&plan, &[1.5, 1.5])),
        &mut twin_first_scratch,
    )
    .expect("the twin first step runs");
    let epoch_before = mutated.dwellings[0].roster_epoch();
    let departed = sorted_group_names(&mutated.dwellings[0], UsageGroup::WaterHeaters)[0].clone();
    mutated.dwellings[0]
        .remove_equipment(&departed)
        .expect("the water heater leaves");
    twin.dwellings[0]
        .remove_equipment(&departed)
        .expect("the twin's water heater leaves");
    assert!(
        mutated.dwellings[0].roster_epoch() > epoch_before,
        "the roster mutation advances the home's epoch"
    );
    // The reused scratch still serves the home after removal; a stale cache
    // would fail validation naming the departed equipment.
    mutated
        .step_batch_into(
            &mut [BatchOutput {
                plan: &mutated_observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[0.75, 0.75])),
            &mut scratch,
        )
        .expect("the mutated home expands its new roster");
    let mut twin_scratch = BatchStepScratch::default();
    twin.step_batch_into(
        &mut [BatchOutput {
            plan: &twin_observation,
            out: &mut rows,
        }],
        None,
        Some((&plan, &[0.75, 0.75])),
        &mut twin_scratch,
    )
    .expect("the fresh-scratch twin step runs");
    assert_eq!(checkpoints(&mutated), checkpoints(&twin));
}

/// A late-row refusal in a reserved-target row leaves every earlier home,
/// the step counter and every output slot untouched.
#[test]
fn reserved_target_late_row_fault_is_atomic() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = heterogeneous_fleet(dir.path(), 1);
    let plan = ActionPlan::compile(
        &[
            ("@occupancy".to_string(), "occupancy_multiplier".to_string()),
            (
                "@natural_ventilation".to_string(),
                "open_fraction".to_string(),
            ),
        ],
        &HashMap::from([
            ("@occupancy".to_string(), "OccupancyMultiplier".to_string()),
            (
                "@natural_ventilation".to_string(),
                "NaturalVentilationOpenFraction".to_string(),
            ),
        ]),
        &[(0.0, 3.0), (-1.0, 1.0)],
    )
    .expect("the dwelling-target plan compiles");
    let fields = power_fields();
    let observation = fleet.observation_plan(&fields).expect("the layout");
    let sentinel = 0.125;
    let mut rows = vec![sentinel; fleet.len()];
    let mut scratch = BatchStepScratch::default();
    let before = checkpoints(&fleet);
    let step_before = fleet.current_step();

    let err = fleet
        .step_batch_into(
            &mut [BatchOutput {
                plan: &observation,
                out: &mut rows,
            }],
            None,
            Some((&plan, &[2.0, -1.0, 1.5, -0.5])),
            &mut scratch,
        )
        .expect_err("the final home's non-release negative override fails closed");
    assert!(
        matches!(
            err,
            FleetError::ActionRowRejected {
                index: 1,
                bldg_id: 2,
                ..
            }
        ),
        "got: {err:?}"
    );
    assert!(
        err.to_string().contains("negative") && err.to_string().contains("-1"),
        "{err}"
    );
    assert_eq!(checkpoints(&fleet), before, "no home mutated");
    assert_eq!(fleet.current_step(), step_before, "no step advanced");
    assert!(
        rows.iter().all(|&value| value == sentinel),
        "no output slot written"
    );
    assert_eq!(
        fleet.dwellings[0].occupancy_multiplier(),
        1.0,
        "the first home's valid row did not land"
    );
    assert_eq!(
        fleet.dwellings[0].natural_ventilation_open_fraction_override(),
        None
    );
}

/// The five-column reserved-target batch step allocates exactly what the
/// plain `step_into` path allocates once its target caches are warm: no
/// per-step expansion or dwelling-setter allocation.
#[test]
fn reserved_five_column_batch_step_adds_no_steady_state_allocation() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fields = power_fields();
    let width = fields.len();
    let measured_steps = 4;

    let mut plain = plain_homes(dir.path(), 0);
    let mut batched = plain_homes(dir.path(), 0);
    let observation = batched.observation_plan(&fields).expect("the layout");
    let plan = five_column_plan();
    let actions = [
        1.25_f64,
        0.75,
        1.5,
        2.0,
        hares_core::action_plan::NAT_VENT_RELEASE,
        1.25,
        0.75,
        1.5,
        2.0,
        0.5,
    ];
    let mut rows = vec![f64::NAN; batched.len() * width];
    let mut scratch = BatchStepScratch::default();
    let mut results: Vec<std::result::Result<StepResult, SimError>> = Vec::new();

    let measurement_pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("the one-worker measurement pool builds");
    measurement_pool.install(|| {
        // Warm both legs: allocations at first use (including the resolved
        // group target caches) are paid before the measured window.
        plain.step_into(&mut results).expect("the plain first step");
        batched
            .step_batch_into(
                &mut [BatchOutput {
                    plan: &observation,
                    out: &mut rows,
                }],
                None,
                Some((&plan, &actions)),
                &mut scratch,
            )
            .expect("the batch first step");

        let before = hares_types::alloc_count::thread_allocations()
            .expect("the fleet test binary installs the counting allocator");
        for _ in 0..measured_steps {
            plain.step_into(&mut results).expect("the plain steps run");
        }
        let after_plain = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        for _ in 0..measured_steps {
            batched
                .step_batch_into(
                    &mut [BatchOutput {
                        plan: &observation,
                        out: &mut rows,
                    }],
                    None,
                    Some((&plan, &actions)),
                    &mut scratch,
                )
                .expect("the batch steps run");
        }
        let after_batch = hares_types::alloc_count::thread_allocations()
            .expect("the counting allocator is installed");
        let plain_allocations = after_plain - before;
        let batch_allocations = after_batch - after_plain;
        assert!(
            plain_allocations > 0,
            "the plain leg's window must see the step path's own allocations"
        );
        assert_eq!(
            batch_allocations, plain_allocations,
            "the five-column reserved-target batch path allocated {batch_allocations} times \
             against the plain step path's {plain_allocations}"
        );
    });
}
