//! The fleet's shared observation layout over a heterogeneous roster: one
//! field list resolved against every home, the channels only some homes
//! carry filling their declared placeholder, and the fleet identity a plan
//! is stamped with.

use super::*;
use crate::fleet::BatchObservationPlan;
use hares_core::FieldBinding;

/// A roster of two plain sample homes, neither of which carries a
/// battery.
fn plain_roster_fleet(dir: &Path) -> SteppableFleet {
    let homes = (0..2)
        .map(|index| roster_home(dir, fixture_hpxml_path(), index as i64 + 1, None))
        .collect();
    steppable_roster(dir, homes)
}

/// A roster of two PV+battery homes: both publish the automatic battery
/// management actor's telemetry channels.
fn battery_roster_fleet(dir: &Path) -> SteppableFleet {
    let homes = (0..2)
        .map(|index| {
            roster_home(
                dir,
                sample_fixtures().join("base-pv-battery.xml"),
                index as i64 + 1,
                battery_bms_overrides(),
            )
        })
        .collect();
    steppable_roster(dir, homes)
}

/// A channel only some homes carry still yields one layout: the homes that
/// carry it read their own state, the homes that do not write the
/// channel's declared placeholder (0.0 for an absent power channel, NaN
/// for an absent state channel), and every dwelling's plan keeps the
/// field's declared unit.
#[test]
fn union_plan_fills_channels_absent_on_some_homes() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = mixed_roster_fleet(dir.path());
    let fields: Vec<String> = [
        "battery_soc",
        "equipment_power[Battery]",
        "end_use_electric_w[pv]",
        "zone_temp[Indoor]",
        "total_power_w",
    ]
    .iter()
    .map(|field| (*field).to_string())
    .collect();

    let plan = fleet
        .observation_plan(&fields)
        .expect("the union of both homes' channels resolves");
    assert_eq!(plan.fleet_id(), fleet.fleet_id());

    let batch = plan.batch();
    assert_eq!(batch.n_dwellings(), 2);
    assert_eq!(batch.n_fields(), fields.len());
    assert_eq!(batch.fields(), fields.as_slice());
    assert_eq!(
        batch.field_units(),
        [
            Unit::Fraction,
            Unit::Watt,
            Unit::Watt,
            Unit::Celsius,
            Unit::Watt,
        ],
        "every field keeps its declared unit across the roster"
    );
    assert_eq!(
        batch.dwelling_plans()[0]
            .field_bindings()
            .collect::<Vec<_>>(),
        vec![
            FieldBinding::Missing,
            FieldBinding::Missing,
            FieldBinding::Bound,
            FieldBinding::Bound,
            FieldBinding::Bound,
        ],
        "the plain home carries only the end-use, zone and total-power channels"
    );
    assert!(
        batch.dwelling_plans()[1]
            .field_bindings()
            .all(|binding| binding == FieldBinding::Bound),
        "the PV+battery home carries every requested channel"
    );
    for dwelling_plan in batch.dwelling_plans() {
        assert_eq!(
            dwelling_plan.field_units(),
            batch.field_units(),
            "a plan's unit metadata does not depend on which home resolved the field"
        );
    }

    fleet.step().expect("the mixed roster steps");
    let mut rows = vec![vec![f64::NAN; fields.len()]; fleet.len()];
    for ((dwelling, dwelling_plan), row) in fleet
        .dwellings
        .iter()
        .zip(batch.dwelling_plans())
        .zip(rows.iter_mut())
    {
        dwelling
            .observe_into(dwelling_plan, row)
            .expect("each home's row fills");
    }

    assert!(
        rows[0][0].is_nan(),
        "the plain home's absent battery SoC is unknown, got {}",
        rows[0][0]
    );
    assert_eq!(
        rows[0][1], 0.0,
        "the plain home's absent battery power carries no flow"
    );
    assert_eq!(
        rows[0][2], 0.0,
        "the plain home's absent PV end use carries no power"
    );
    assert!(
        rows[1][0].is_finite() && (0.0..=1.0).contains(&rows[1][0]),
        "the battery home reports its SoC, got {}",
        rows[1][0]
    );
    assert!(
        rows[1][1].is_finite(),
        "the battery home reports its battery power, got {}",
        rows[1][1]
    );
    for (index, row) in rows.iter().enumerate() {
        for (field, value) in fields.iter().zip(row).skip(2) {
            assert!(
                value.is_finite(),
                "dwelling {index} reads `{field}` from its own state, got {value}"
            );
        }
    }
}

/// Zone, EV and auxiliary channels keep one fleet layout when only some
/// homes carry their targets: absent state reads as NaN and an absent
/// zone's energy-balance flow reads as zero through the live executor.
#[test]
fn union_plan_fills_absent_zone_ev_and_aux_channels() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let ev_hpxml = dir.path().join("garage-ev.xml");
    let garage = std::fs::read_to_string(sample_fixtures().join("base-enclosure-garage.xml"))
        .expect("the garage sample reads");
    let ev = "<Vehicles>\
         <Vehicle>\
         <SystemIdentifier id=\"FleetEV\"/>\
         <VehicleType><BatteryElectricVehicle>\
         <Battery><NominalCapacity><Units>kWh</Units><Value>75</Value></NominalCapacity></Battery>\
         <ConnectedCharger idref=\"FleetEVCharger\"/>\
         </BatteryElectricVehicle></VehicleType>\
         </Vehicle>\
         </Vehicles>\
         <ElectricVehicleChargers>\
         <ElectricVehicleCharger>\
         <SystemIdentifier id=\"FleetEVCharger\"/>\
         <ChargingLevel>2</ChargingLevel>\
         <ChargingPower>11500</ChargingPower>\
         </ElectricVehicleCharger>\
         </ElectricVehicleChargers>";
    write_temp_file(
        &ev_hpxml,
        &garage.replacen("</Systems>", &format!("{ev}</Systems>"), 1),
    );
    let mut fleet = steppable_roster(
        dir.path(),
        vec![
            roster_home(dir.path(), fixture_hpxml_path(), 1, None),
            roster_home(dir.path(), ev_hpxml, 2, None),
            roster_home(
                dir.path(),
                sample_fixtures().join("base-hvac-multiple.xml"),
                3,
                None,
            ),
        ],
    );
    let garage_zones = fleet
        .telemetry(1)
        .expect("the garage home's telemetry builds")
        .zone_names;
    let plain_zones = fleet
        .telemetry(0)
        .expect("the plain home's telemetry builds")
        .zone_names;
    let backup_zones = fleet
        .telemetry(2)
        .expect("the electric-backup home's telemetry builds")
        .zone_names;
    let garage_zone = garage_zones
        .iter()
        .find(|name| !plain_zones.contains(name) && !backup_zones.contains(name))
        .expect("the garage home carries a zone the other homes lack");
    let fields = vec![
        format!("zone_temp[{garage_zone}]"),
        format!("zone_energy_balance[{garage_zone}]"),
        "ev_connected".to_string(),
        "ev_connected_soc".to_string(),
        "aux_strip_frac".to_string(),
    ];

    let plan = fleet
        .observation_plan(&fields)
        .expect("the zone, EV and auxiliary channels form a union layout");
    let batch = plan.batch();
    assert_eq!(
        batch.field_units(),
        [
            Unit::Celsius,
            Unit::Watt,
            Unit::Boolean,
            Unit::Fraction,
            Unit::Fraction,
        ]
    );
    assert_eq!(
        batch.dwelling_plans()[0]
            .field_bindings()
            .collect::<Vec<_>>(),
        vec![
            FieldBinding::Missing,
            FieldBinding::Missing,
            FieldBinding::Missing,
            FieldBinding::Missing,
            FieldBinding::Bound,
        ],
        "the plain home lacks the garage and EV, while auxiliary strip is a built-in channel"
    );

    fleet.step().expect("the mixed state roster steps");
    let mut rows = vec![vec![0.0; fields.len()]; fleet.len()];
    for ((dwelling, dwelling_plan), row) in fleet
        .dwellings
        .iter()
        .zip(batch.dwelling_plans())
        .zip(rows.iter_mut())
    {
        dwelling
            .observe_into(dwelling_plan, row)
            .expect("each home's state row fills");
    }

    assert!(
        rows[0][0].is_nan(),
        "the plain home's absent garage temperature is unknown"
    );
    assert_eq!(
        rows[0][1], 0.0,
        "the plain home's absent garage carries no energy-balance flow"
    );
    assert!(
        rows[0][2..].iter().all(|value| value.is_nan()),
        "the plain home has no EV or electric auxiliary strip: {:?}",
        &rows[0][2..]
    );
    assert!(
        rows[1][0].is_finite() && rows[1][1].is_finite(),
        "the garage temperature and energy-balance flow read"
    );
    assert!(
        rows[1][2].is_finite() && rows[1][3].is_finite(),
        "the garage home's EV connection and SoC read"
    );
    assert!(
        rows[1][4].is_nan(),
        "the garage home has no electric auxiliary strip"
    );
    assert!(
        rows[2][0].is_nan(),
        "the electric-backup home's absent garage temperature is unknown"
    );
    assert_eq!(
        rows[2][1], 0.0,
        "the electric-backup home's absent garage carries no energy-balance flow"
    );
    assert!(
        rows[2][2..4].iter().all(|value| value.is_nan()),
        "the electric-backup home has no EV: {:?}",
        &rows[2][2..4]
    );
    assert!(
        rows[2][4].is_finite(),
        "the electric-backup home reports its auxiliary strip fraction"
    );
}

/// A field no home carries is refused, naming it: a misspelled or unknown
/// name must never become a placeholder on every row. A name the resolver
/// itself rejects fails closed at the home that rejected it.
#[test]
fn unresolvable_fields_fail_closed_naming_the_field() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_roster_fleet(dir.path());

    for field in [
        "total_power_kwx",
        "end_use_electric_w[not_an_end_use]",
        "heat_flow[not_a_pathway]",
    ] {
        let err = fleet
            .observation_plan(&[field.to_string()])
            .expect_err("the resolver refuses the name");
        assert!(
            matches!(
                &err,
                FleetError::ObservationPlanRejected {
                    index: 0,
                    bldg_id: 1,
                    ..
                }
            ),
            "`{field}` fails at the first home that refuses it, got: {err:?}"
        );
        assert!(
            err.to_string().contains(field),
            "`{field}` is named in the error: {err}"
        );
    }

    for field in [
        "equipment_power[Not A Unit]",
        "zone_temp[Zone9]",
        "ev_connected",
    ] {
        let err = fleet
            .observation_plan(&[field.to_string()])
            .expect_err("no home carries the field");
        assert!(
            matches!(
                &err,
                FleetError::UnresolvedObservationField { field: reported } if reported == field
            ),
            "`{field}` resolves on no dwelling, got: {err:?}"
        );
    }

    let dir = tempdir().expect("temp dir");
    let plain = plain_roster_fleet(dir.path());
    let err = plain
        .observation_plan(&["battery_soc".to_string()])
        .expect_err("no home of the roster carries a battery");
    assert!(
        matches!(
            &err,
            FleetError::UnresolvedObservationField { field } if field == "battery_soc"
        ),
        "a bare alias no home resolves is refused, got: {err:?}"
    );
}

/// An actor telemetry channel resolves on a roster where every home
/// publishes it, and reports the empty unit the engine honestly does not
/// know.
#[test]
fn actor_channel_published_by_every_home_resolves() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = battery_roster_fleet(dir.path());
    let field = "BatteryManagementActor:Battery.soc".to_string();

    let plan = fleet
        .observation_plan(std::slice::from_ref(&field))
        .expect("both homes publish the battery management actor's SoC");
    let batch = plan.batch();
    assert_eq!(batch.fields(), std::slice::from_ref(&field));
    assert_eq!(
        batch.field_units(),
        [Unit::None],
        "an actor channel's unit is the empty unit"
    );
    assert!(
        batch
            .dwelling_plans()
            .iter()
            .all(|dwelling_plan| dwelling_plan.field_bindings().eq([FieldBinding::Bound])),
        "every home binds the actor channel"
    );

    fleet.step().expect("the battery roster steps");
    let mut row = vec![f64::NAN];
    fleet.dwellings[0]
        .observe_into(&batch.dwelling_plans()[0], &mut row)
        .expect("the actor channel reads");
    assert!(
        row[0].is_finite() && (0.0..=1.0).contains(&row[0]),
        "the actor publishes the SoC the last decision read, got {}",
        row[0]
    );
}

/// An actor channel must resolve on every dwelling: a home that does not
/// publish it fails the plan closed, naming the home and the field, rather
/// than filling that home's row with a placeholder.
#[test]
fn actor_channel_absent_on_one_home_fails_closed() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_roster_fleet(dir.path());
    let field = "BatteryManagementActor:Battery.soc";

    let err = fleet
        .observation_plan(&[field.to_string()])
        .expect_err("the plain home publishes no battery management actor");
    assert!(
        matches!(
            &err,
            FleetError::ObservationPlanRejected {
                index: 0,
                bldg_id: 1,
                ..
            }
        ),
        "the error names the home that refused the channel, got: {err:?}"
    );
    let message = err.to_string();
    assert!(
        message.contains(field),
        "the error names the field: {message}"
    );
}

/// An empty field list is a valid zero-width layout: no channel is
/// requested, so no home has to carry one.
#[test]
fn empty_field_list_compiles_a_zero_width_plan() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = mixed_roster_fleet(dir.path());

    let plan = fleet
        .observation_plan(&[])
        .expect("an empty field list requests nothing");
    let batch = plan.batch();
    assert_eq!(batch.n_fields(), 0);
    assert_eq!(batch.n_dwellings(), 2);
    assert!(batch.fields().is_empty());
    assert!(batch.field_units().is_empty());
    assert!(
        batch
            .dwelling_plans()
            .iter()
            .all(hares_core::ObservationPlan::is_empty),
        "every home's plan fills nothing"
    );

    fleet.step().expect("the mixed roster steps");
    for (dwelling, dwelling_plan) in fleet.dwellings.iter().zip(batch.dwelling_plans()) {
        dwelling
            .observe_into(dwelling_plan, &mut [])
            .expect("a zero-width row fills");
    }
}

/// A plan needs at least one home to resolve its fields against.
#[test]
fn empty_dwelling_roster_is_refused() {
    for fields in [vec!["total_power_w".to_string()], Vec::new()] {
        let err = BatchObservationPlan::compile(&[], &fields)
            .expect_err("a plan cannot resolve fields without a home, even zero fields");
        assert!(
            matches!(err, FleetError::EmptyObservationPlanDwellings),
            "got: {err:?}"
        );
    }
}

/// Distinct fleets carry distinct process-unique identities, and a plan
/// keeps the identity of the fleet it was compiled over across a snapshot
/// and restore of that fleet.
#[test]
fn fleet_identity_is_unique_and_survives_snapshot_and_restore() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let mut fleet = mixed_roster_fleet(dir.path());
    let other = mixed_roster_fleet(dir.path());
    assert_ne!(
        fleet.fleet_id(),
        other.fleet_id(),
        "every constructed fleet takes a fresh identity"
    );

    let plan = fleet
        .observation_plan(&["total_power_w".to_string()])
        .expect("the channel resolves on both homes");
    let fleet_id = fleet.fleet_id();
    assert_eq!(plan.fleet_id(), fleet_id, "the plan carries its fleet's id");
    plan.check_fleet(&fleet)
        .expect("the plan belongs to the fleet it was compiled over");
    let err = plan
        .check_fleet(&other)
        .expect_err("a plan offered to another fleet is refused");
    assert!(
        matches!(
            err,
            FleetError::PlanFleetMismatch { plan: plan_id, fleet: other_id }
                if plan_id == fleet_id && other_id == other.fleet_id()
        ),
        "the error names both identities, got: {err:?}"
    );

    let snapshot = fleet.snapshot_state(None).expect("the fleet snapshots");
    fleet.step().expect("the fleet steps");
    fleet
        .restore_state(&snapshot, None)
        .expect("the fleet restores");
    assert_eq!(
        fleet.fleet_id(),
        fleet_id,
        "restoring the fleet keeps its identity"
    );
    assert_eq!(
        plan.fleet_id(),
        fleet_id,
        "the plan keeps the identity it was compiled under"
    );
}

/// Compiling a batch observation plan with an actor-telemetry channel over a
/// multi-home fleet emits the throttled actor-resolution warning once per
/// batch compile rather than once per dwelling.
#[test]
fn actor_channel_compile_warns_once_per_fleet_batch() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = battery_roster_fleet(dir.path());
    assert!(
        fleet.len() >= 2,
        "deduplication requires at least two homes"
    );
    let fields = vec![
        "BatteryManagementActor:Battery.soc".to_string(),
        "soc".to_string(),
    ];

    let logs = captured_logs(tracing::Level::WARN, || {
        fleet
            .observation_plan(&fields)
            .expect("every battery home publishes the actor channel");
    });

    let dot_warnings = logs
        .matches("resolving observation field via actor_telemetry (throttled to once per run)")
        .count();
    let bare_warnings = logs
        .matches("resolving observation field via actor_telemetry (bare name, throttled to once per run)")
        .count();
    assert_eq!(
        dot_warnings, 1,
        "dot actor-telemetry resolution warns once per batch compile, got {dot_warnings}:\n{logs}"
    );
    assert_eq!(
        bare_warnings, 1,
        "bare actor-telemetry resolution warns once per batch compile, got {bare_warnings}:\n{logs}"
    );
}

/// A roster pairing the plain base home with the basement-and-garage
/// home, so the two shells assemble different RC mass-node topologies.
fn mixed_topology_fleet(dir: &Path) -> SteppableFleet {
    let homes = vec![
        roster_home(dir, fixture_hpxml_path(), 1, None),
        roster_home(
            dir,
            sample_fixtures().join("base-foundation-basement-garage.xml"),
            2,
            None,
        ),
    ];
    steppable_roster(dir, homes)
}

/// An RC mass-node id the roster's second home carries and its first does
/// not: the fixture pair's shells assemble different topologies, so a
/// field over this id binds on one home and placeholder-resolves on its
/// sibling. The assertion doubles as the fixture-sanity precondition for
/// both heterogeneous-topology tests.
fn discriminating_mass_node(fleet: &SteppableFleet) -> u32 {
    let first_home_nodes: std::collections::HashSet<_> = fleet.dwellings[0]
        .thermal_solver()
        .mass_node_ids()
        .into_iter()
        .collect();
    fleet.dwellings[1]
        .thermal_solver()
        .mass_node_ids()
        .into_iter()
        .find(|id| !first_home_nodes.contains(id))
        .expect("the fixture pair must differ in mass-node topology")
        .0
}

fn mass_node_field(id: u32) -> String {
    format!("mass_node_temp[{id}]")
}

/// A fleet plan over zone and power channels binds no mass node on any
/// home: no thermal epoch is stamped, the guard reports absent, and the
/// plan passes the fleet check at every topology age.
#[test]
fn fleet_plan_without_mass_node_channels_needs_no_thermal_epoch_guard() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = plain_roster_fleet(dir.path());
    let fields: Vec<String> = ["zone_temp[Indoor]", "total_power_w"]
        .iter()
        .map(|field| (*field).to_string())
        .collect();

    let plan = fleet
        .observation_plan(&fields)
        .expect("the channels resolve on every home");
    assert!(!plan.has_thermal_epoch_guard());
    assert_eq!(
        plan.required_thermal_epochs(),
        vec![None, None],
        "no home's plan binds a mass node, so none stamps an epoch"
    );
    for currents in [[0_u64, 0].as_slice(), &[0, 42], &[7, 7]] {
        plan.check_thermal_epochs(currents)
            .expect("a mass-free fleet plan is epoch-independent");
    }

    // Restamping a mass-free fleet plan still stamps nothing: there is no
    // binding an envelope patch could invalidate.
    let stamped = plan
        .with_thermal_epochs(&[3, 3])
        .expect("one entry per home");
    assert_eq!(stamped.required_thermal_epochs(), vec![None, None]);
    stamped
        .check_thermal_epochs(&[100, 0])
        .expect("the restamped mass-free plan stays epoch-independent");
}

/// The thermal epoch slices must hold one entry per dwelling, in fleet
/// order, on both the restamp and the check.
#[test]
fn fleet_thermal_epoch_slices_must_match_the_roster_length() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = plain_roster_fleet(dir.path());
    let fields: Vec<String> = ["zone_temp[Indoor]"]
        .iter()
        .map(|field| (*field).to_string())
        .collect();
    let plan = fleet
        .observation_plan(&fields)
        .expect("the channel resolves on every home");

    let err = plan
        .check_thermal_epochs(&[0])
        .expect_err("a short current-epoch slice must fail closed");
    assert!(
        matches!(
            err,
            FleetError::ObservationThermalEpochLength {
                expected: 2,
                got: 1
            }
        ),
        "the error is a structured fleet length error: {err}"
    );
    let message = err.to_string();
    assert!(
        message.contains("1 entries") && message.contains("2 dwelling plans"),
        "the error names both counts: {message}"
    );

    let err = plan
        .with_thermal_epochs(&[0, 0, 0])
        .expect_err("a long restamp slice must fail closed");
    assert!(
        matches!(
            err,
            FleetError::ObservationThermalEpochLength {
                expected: 2,
                got: 3
            }
        ),
        "the restamp length error is structured: {err}"
    );
    assert!(
        err.to_string().contains("3 entries"),
        "the error names the restamp slice length: {err}"
    );
}

/// The guard is selective per home: under `MissingFieldPolicy::NaN` a
/// mass-node field the shell does not carry placeholder-resolves and
/// stamps nothing, while the sibling whose shell carries the node binds
/// it and fails closed when its topology advances, naming its fleet
/// index.
#[test]
fn thermal_epoch_guard_tracks_only_mass_node_bound_dwellings() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_topology_fleet(dir.path());
    let discriminating = discriminating_mass_node(&fleet);

    let fields: Vec<String> = vec!["total_power_w".to_string(), mass_node_field(discriminating)];
    let plan = fleet
        .observation_plan(&fields)
        .expect("the node resolves on the basement-and-garage home");

    // A fresh compile stamps the as-assembled epoch 0, and only on the
    // home whose shell actually binds the node.
    assert_eq!(plan.required_thermal_epochs(), vec![None, Some(0)]);
    assert!(plan.has_thermal_epoch_guard());
    let batch = plan.batch();
    assert!(
        !batch.dwelling_plans()[0].binds_mass_node_temp()
            && batch.dwelling_plans()[1].binds_mass_node_temp(),
        "only the second home's shell carries the node"
    );
    assert_eq!(
        batch.dwelling_plans()[0]
            .field_bindings()
            .collect::<Vec<_>>(),
        vec![FieldBinding::Bound, FieldBinding::Missing],
        "the node is absent from the first home, so its field placeholder-resolves"
    );

    // Advancing only the unbound home's epoch keeps the fleet plan valid.
    plan.check_thermal_epochs(&[5, 0])
        .expect("the unbound home's plan is epoch-independent");

    let err = plan
        .check_thermal_epochs(&[5, 5])
        .expect_err("the bound home must fail closed once its topology advances");
    assert!(
        matches!(
            err,
            FleetError::ObservationThermalEpochMismatch {
                index: 1,
                bldg_id: 2,
                required_epoch: 0,
                current_epoch: 5,
            }
        ),
        "the error is a structured fleet epoch mismatch: {err}"
    );
    let message = err.to_string();
    assert!(
        message.contains("dwelling 2 at index 1")
            && message.contains("thermal epoch 0")
            && message.contains("epoch 5"),
        "the error names the dwelling and both epochs: {message}"
    );

    // Restamping records the rebound: the bound home adopts the new
    // epoch, the unbound one stays unstamped and passes at any age.
    let stamped = plan
        .with_thermal_epochs(&[9, 9])
        .expect("one entry per home");
    assert_eq!(stamped.required_thermal_epochs(), vec![None, Some(9)]);
    assert_eq!(stamped.fleet_id(), fleet.fleet_id());
    assert_eq!(stamped.batch().fields(), fields.as_slice());
    stamped
        .check_fleet(&fleet)
        .expect("restamping preserves the plan's fleet identity");
    stamped
        .check_thermal_epochs(&[100, 9])
        .expect("the unbound home advances arbitrarily");
    let err = stamped
        .check_thermal_epochs(&[100, 100])
        .expect_err("the rebound epoch is enforced fail-closed");
    assert!(
        err.to_string().contains("dwelling 2 at index 1")
            && err.to_string().contains("thermal epoch 9")
            && err.to_string().contains("epoch 100"),
        "the restamped mismatch still names the dwelling and both epochs: {err}"
    );
}

/// The batch-level helpers mirror the fleet-level ones on the compiled
/// layout itself.
#[test]
fn batch_plan_stamps_and_checks_thermal_epochs_selectively() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_topology_fleet(dir.path());
    let discriminating = discriminating_mass_node(&fleet);
    let fields: Vec<String> = vec!["total_power_w".to_string(), mass_node_field(discriminating)];

    let batch = BatchObservationPlan::compile(&fleet.dwellings, &fields)
        .expect("the node resolves on the basement-and-garage home");
    assert_eq!(batch.required_thermal_epochs(), vec![None, Some(0)]);
    assert!(batch.has_thermal_epoch_guard());

    let err = batch
        .clone()
        .with_thermal_epochs(&[2])
        .expect_err("a short restamp slice must fail closed");
    assert!(
        err.to_string().contains("1 entries") && err.to_string().contains("2 dwelling plans"),
        "the error names both counts: {err}"
    );

    let stamped = batch
        .with_thermal_epochs(&[2, 2])
        .expect("one entry per dwelling");
    stamped
        .check_thermal_epochs(&[8, 2])
        .expect("the unbound dwelling advances arbitrarily");
    let err = stamped
        .check_thermal_epochs(&[8, 8])
        .expect_err("the bound dwelling must fail closed");
    assert!(
        err.to_string().contains("dwelling 2 at index 1")
            && err.to_string().contains("thermal epoch 2")
            && err.to_string().contains("epoch 8"),
        "the error names the dwelling and both epochs: {err}"
    );
}

#[test]
fn check_thermal_epochs_mismatch_identifies_bldg_id_and_roster_index() {
    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_topology_fleet(dir.path());
    let discriminating = discriminating_mass_node(&fleet);
    let fields: Vec<String> = vec!["total_power_w".to_string(), mass_node_field(discriminating)];

    let plan = fleet
        .observation_plan(&fields)
        .expect("the node resolves on the second home (bldg_id 2 at index 1)");
    let err = plan
        .check_thermal_epochs(&[5, 5])
        .expect_err("advancing the bound home's epoch must fail closed");
    let message = err.to_string();
    assert!(
        matches!(
            err,
            FleetError::ObservationThermalEpochMismatch {
                index: 1,
                bldg_id: 2,
                required_epoch: 0,
                current_epoch: 5,
            }
        ),
        "fleet epoch mismatch must be a structured fleet error: {err}"
    );
    assert!(
        message.contains("dwelling 2 at index 1")
            && message.contains("thermal epoch 0")
            && message.contains("epoch 5"),
        "fleet epoch mismatch must identify the dwelling by bldg_id and roster index: {message}"
    );
}

#[test]
fn thermal_epoch_guard_errors_propagate_through_fleet_result() {
    fn guard_like(plan: &FleetObservationPlan, epochs: &[u64]) -> crate::fleet::Result<()> {
        plan.check_thermal_epochs(epochs)?;
        Ok(())
    }

    let _exclusive = exclusive();
    let dir = tempdir().expect("temp dir");
    let fleet = mixed_topology_fleet(dir.path());
    let discriminating = discriminating_mass_node(&fleet);
    let fields: Vec<String> = vec!["total_power_w".to_string(), mass_node_field(discriminating)];
    let plan = fleet
        .observation_plan(&fields)
        .expect("the node resolves on the second home");
    guard_like(&plan, &[0, 0]).expect("matching epochs propagate cleanly");
    let err = guard_like(&plan, &[5, 5]).expect_err("mismatch propagates through ?");
    assert!(
        matches!(err, FleetError::ObservationThermalEpochMismatch { .. }),
        "the propagated error keeps its fleet variant: {err}"
    );
}
