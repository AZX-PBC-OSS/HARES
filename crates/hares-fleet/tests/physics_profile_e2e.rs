//! Assembled end-to-end physics-profile fleet tests: real TOML simulation
//! configs drive fleet construction and from_resstock propagation,
//! homogeneity rejection, and same-profile/cross-profile fleet snapshot
//! continuation through the production fleet entry points.

use std::path::PathBuf;

use hares_core::{DwellingConfig, DwellingSettings, SimulationConfig, StepResult};
use hares_fleet::fleet::FleetError;
use hares_fleet::{Fleet, SteppableFleet};
use hares_input::{DefaultsSource, InputSource, PhysicsProfile, ResStockVersion, WeatherInput};
use hares_types::HaresError;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn sim_config_from_toml(profile: PhysicsProfile) -> SimulationConfig {
    SimulationConfig::from_toml(&format!(
        r#"start_time = "2023-01-15T10:00:00-07:00"
duration = 600
time_res = 60
warmup = "disabled"
physics_profile = "{}"
"#,
        profile.as_str()
    ))
    .unwrap_or_else(|err| panic!("{profile} config TOML parses: {err}"))
}

fn dwelling_config(profile: PhysicsProfile, bldg_id: i64) -> DwellingConfig {
    let root = repo_root();
    DwellingConfig {
        hpxml: InputSource::Path(root.join("tests/fixtures/hpxml/ochre_samples/base.xml")),
        schedule: Some(InputSource::Path(
            root.join("data/examples/BEopt_example_schedule.csv"),
        )),
        weather: WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
        ),
        defaults: DefaultsSource::directory(root.join("python/hares/defaults")),
        settings: DwellingSettings::new(sim_config_from_toml(profile), None, bldg_id, None),
        zone_manifest: None,
    }
}

fn assert_step_bitwise(actual: &StepResult, expected: &StepResult, context: &str) {
    assert_eq!(actual.timestamp, expected.timestamp, "{context}: timestamp");
    for (name, left, right) in [
        (
            "net_electric_power_w",
            actual.net_electric_power_w,
            expected.net_electric_power_w,
        ),
        (
            "hvac_heating_w",
            actual.hvac_heating_w,
            expected.hvac_heating_w,
        ),
        (
            "hvac_cooling_w",
            actual.hvac_cooling_w,
            expected.hvac_cooling_w,
        ),
        ("gas_power_w", actual.gas_power_w, expected.gas_power_w),
    ] {
        assert_eq!(
            left.to_bits(),
            right.to_bits(),
            "{context}: {name} differs on bits"
        );
    }
    assert_eq!(
        actual.zone_temperatures_c.len(),
        expected.zone_temperatures_c.len(),
        "{context}: zone count differs"
    );
    for ((actual_zone, actual_temp), (expected_zone, expected_temp)) in actual
        .zone_temperatures_c
        .iter()
        .zip(&expected.zone_temperatures_c)
    {
        assert_eq!(actual_zone, expected_zone, "{context}: zone id differs");
        assert_eq!(
            actual_temp.to_bits(),
            expected_temp.to_bits(),
            "{context}: zone {actual_zone:?} temperature differs on bits"
        );
    }
}

fn assert_heterogeneous(
    err: FleetError,
    expected: (usize, i64, PhysicsProfile, usize, i64, PhysicsProfile),
) {
    let message = err.to_string();
    match err {
        FleetError::HeterogeneousPhysicsProfiles {
            first_index,
            first_bldg_id,
            first_profile,
            second_index,
            second_bldg_id,
            second_profile,
        } => {
            assert_eq!(
                (
                    first_index,
                    first_bldg_id,
                    first_profile,
                    second_index,
                    second_bldg_id,
                    second_profile
                ),
                expected
            );
        }
        other => panic!("expected HeterogeneousPhysicsProfiles, got: {other:?}"),
    }
    assert!(
        message.contains("different physics profiles")
            && message.contains(&format!("'{}'", expected.2))
            && message.contains(&format!("'{}'", expected.5)),
        "the error names both profiles: {message}"
    );
}

fn steppable_fleet(profile: PhysicsProfile) -> SteppableFleet {
    let (fleet, errors) = SteppableFleet::from_configs(
        vec![dwelling_config(profile, 1), dwelling_config(profile, 2)],
        0,
    )
    .unwrap_or_else(|err| panic!("{profile}: homogeneous steppable fleet builds: {err}"));
    assert!(
        errors.is_empty(),
        "{profile}: every home builds: {errors:?}"
    );
    fleet
}

#[test]
fn physics_profile_toml_fleet_homogeneity_and_from_resstock_propagation() {
    let accurate = Fleet::from_buildings(vec![
        dwelling_config(PhysicsProfile::Accurate, 1),
        dwelling_config(PhysicsProfile::Accurate, 2),
    ])
    .expect("a homogeneous accurate fleet builds");
    assert!(
        accurate
            .home_configs()
            .iter()
            .all(|config| config.settings.sim_config.physics_profile == PhysicsProfile::Accurate)
    );

    let err = Fleet::from_buildings(vec![
        dwelling_config(PhysicsProfile::Accurate, 1),
        dwelling_config(PhysicsProfile::Accurate, 2),
        dwelling_config(PhysicsProfile::Fast, 3),
    ])
    .expect_err("Fleet::from_buildings rejects a mixed profile fleet");
    assert_heterogeneous(
        err,
        (0, 1, PhysicsProfile::Accurate, 2, 3, PhysicsProfile::Fast),
    );

    let err = SteppableFleet::from_configs(
        vec![
            dwelling_config(PhysicsProfile::Accurate, 1),
            dwelling_config(PhysicsProfile::Fast, 2),
        ],
        0,
    )
    .expect_err("SteppableFleet::from_configs rejects a mixed profile fleet");
    assert_heterogeneous(
        err,
        (0, 1, PhysicsProfile::Accurate, 1, 2, PhysicsProfile::Fast),
    );

    let fast = steppable_fleet(PhysicsProfile::Fast);
    assert_eq!(fast.len(), 2);

    let root = repo_root();
    let fixtures = root.join("tests/fixtures/resstock/2025.1");
    let defaults = root.join("python/hares/defaults");
    for (requested, expected) in [
        (None, PhysicsProfile::Accurate),
        (Some(PhysicsProfile::Fast), PhysicsProfile::Fast),
    ] {
        let fleet = Fleet::from_resstock(
            &fixtures.join("metadata_fleet3.parquet"),
            &fixtures,
            &fixtures.join("weather"),
            Some(ResStockVersion::V2025_1),
            None,
            None,
            None,
            &defaults,
            None,
            requested,
        )
        .unwrap_or_else(|err| panic!("from_resstock({requested:?}) builds: {err}"));
        let configs = fleet.home_configs();
        assert_eq!(configs.len(), 3, "every ResStock home is built");
        for config in configs {
            assert_eq!(
                config.settings.sim_config.physics_profile, expected,
                "requested {requested:?} reaches every home's SimulationConfig"
            );
        }
    }
}

#[test]
fn physics_profile_steppable_fleet_snapshot_continuation_and_cross_profile_refusal() {
    for profile in [PhysicsProfile::Accurate, PhysicsProfile::Fast] {
        let mut source = steppable_fleet(profile);
        for _ in 0..2 {
            source.step().expect("source fleet steps before snapshot");
        }
        let state = source.snapshot_state(None).expect("source fleet snapshots");
        let forward: Vec<Vec<StepResult>> = (0..2)
            .map(|_| {
                source
                    .step()
                    .expect("source fleet continues")
                    .into_iter()
                    .map(|step| step.expect("source home step succeeds"))
                    .collect()
            })
            .collect();

        let mut restored = steppable_fleet(profile);
        restored
            .restore_state(&state, None)
            .unwrap_or_else(|err| panic!("{profile}: same-profile restore succeeds: {err}"));
        assert_eq!(restored.current_step(), 2);
        for (index, expected_steps) in forward.iter().enumerate() {
            let actual_steps: Vec<StepResult> = restored
                .step()
                .expect("restored fleet continues")
                .into_iter()
                .map(|step| step.expect("restored home step succeeds"))
                .collect();
            assert_eq!(actual_steps.len(), expected_steps.len());
            for (home, (actual, expected)) in actual_steps.iter().zip(expected_steps).enumerate() {
                assert_step_bitwise(
                    actual,
                    expected,
                    &format!("{profile} post-restore step {index} home {home}"),
                );
            }
        }
    }

    let mut source = steppable_fleet(PhysicsProfile::Fast);
    source.step().expect("fast source steps");
    let fast_snapshot = source.snapshot_state(None).expect("fast snapshot encodes");

    let mut target = steppable_fleet(PhysicsProfile::Accurate);
    target.step().expect("accurate target steps");
    let before = target
        .snapshot_state(None)
        .expect("accurate target snapshots before refusal");
    let err = target
        .restore_state(&fast_snapshot, None)
        .expect_err("cross-profile fleet snapshot restore must fail");
    match err {
        FleetError::RestoreFailed {
            index,
            bldg_id,
            source,
        } => {
            assert_eq!(index, 0);
            assert_eq!(bldg_id, 1);
            let HaresError::InvalidState(message) = source else {
                panic!("expected HaresError::InvalidState, got: {source:?}");
            };
            assert!(
                message.contains("bldg_id 1")
                    && message.contains("'fast'")
                    && message.contains("'accurate'")
                    && message.contains("save a new checkpoint"),
                "the refusal names bldg_id, both profiles, and remediation: {message}"
            );
        }
        other => panic!("expected RestoreFailed, got: {other:?}"),
    }
    assert_eq!(target.current_step(), 1);
    assert_eq!(
        target
            .snapshot_state(None)
            .expect("accurate target snapshots after refusal"),
        before,
        "a refused cross-profile restore leaves every dwelling unmodified"
    );
}
