//! The fleet's shared observation layout over a heterogeneous roster: one
//! field list resolved against every home, the channels only some homes
//! carry filling their declared placeholder, and the fleet identity a plan
//! is stamped with.

use super::*;
use crate::fleet::BatchObservationPlan;
use hares_core::FieldBinding;

/// The unit tests' shared schedule and weather files in `dir`.
fn write_fleet_inputs(dir: &Path) {
    write_temp_file(&dir.join("schedule.csv"), &build_schedule_csv());
    write_temp_file(&dir.join("weather.epw"), &build_epw_8760());
}

/// One home of a roster: the sample HPXML at `hpxml`, on the shared
/// schedule, weather, defaults and time grid.
fn roster_home(
    dir: &Path,
    hpxml: PathBuf,
    bldg_id: i64,
    overrides: Option<serde_json::Value>,
) -> DwellingConfig {
    let mut settings = DwellingSettings::new(
        simulation_config(dir.join(format!("output-{bldg_id}.csv"))),
        overrides,
        bldg_id,
        None,
    );
    // The roster's reports stay in memory: no home writes a file, so a
    // stepped fleet leaves nothing behind and its homes restore from
    // checkpoints.
    for report in &mut settings.sim_config.reports {
        report.destination = hares_input::Destination::Memory;
    }
    DwellingConfig {
        hpxml: InputSource::Path(hpxml),
        schedule: Some(InputSource::Path(dir.join("schedule.csv"))),
        weather: WeatherInput::Path(dir.join("weather.epw")),
        defaults: DefaultsSource::directory(repo_defaults_path()),
        settings,
    }
}

/// The sample HPXML fixtures' directory.
fn sample_fixtures() -> PathBuf {
    repo_root().join("tests/fixtures/hpxml/ochre_samples")
}

/// Builds a fleet from `homes`, asserting every home built.
fn steppable_roster(dir: &Path, homes: Vec<DwellingConfig>) -> SteppableFleet {
    write_fleet_inputs(dir);
    let (fleet, build_errors) =
        SteppableFleet::from_configs(homes, 0).expect("every sample home builds");
    assert!(
        build_errors.is_empty(),
        "every sample home builds: {build_errors:?}"
    );
    fleet
}

/// The battery home's declared management policy: an automatic
/// self-consumption BMS, which seeds the battery management actor the
/// actor-channel tests read.
fn battery_bms_overrides() -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "Battery": {
            "bms_mode": {"SelfConsumption": {
                "min_soc": 0.1,
                "max_soc": 1.0,
                "solar_only_charging": false,
                "surplus_deadband_w": 0.0
            }}
        }
    }))
}

/// A mixed roster: dwelling 0 the plain sample, dwelling 1 the PV+battery
/// sample, which publishes a battery management actor and carries the
/// battery and PV equipment the plain home does not.
fn mixed_roster_fleet(dir: &Path) -> SteppableFleet {
    steppable_roster(
        dir,
        vec![
            roster_home(dir, fixture_hpxml_path(), 1, None),
            roster_home(
                dir,
                sample_fixtures().join("base-pv-battery.xml"),
                2,
                battery_bms_overrides(),
            ),
        ],
    )
}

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
