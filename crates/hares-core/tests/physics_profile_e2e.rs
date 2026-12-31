//! Assembled end-to-end physics-profile tests through the production
//! dwelling entry points: a real TOML simulation config drives the build,
//! the resolved physics read-back, stepping, run provenance, and v45
//! checkpoint continuation and cross-profile refusal.

use std::path::PathBuf;

use hares_core::{
    Dwelling, DwellingConfig, DwellingSettings, InteriorConvectionModel, InteriorLongwaveModel,
    ResolvedPhysics, ResolvedPhysicsProfile, WindowInteriorConvectionModel,
};
use hares_input::{DefaultsSource, InputSource, PhysicsProfile, SimulationConfig, WeatherInput};
use hares_types::HaresError;

mod common;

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

fn expected_physics(profile: PhysicsProfile) -> ResolvedPhysics {
    match profile {
        PhysicsProfile::Accurate => ResolvedPhysics {
            profile: ResolvedPhysicsProfile::Accurate,
            interior_longwave: InteriorLongwaveModel::StarMeshExactT4,
            interior_convection: InteriorConvectionModel::TarpPerStep,
            window_interior_convection: WindowInteriorConvectionModel::Iso15099,
        },
        PhysicsProfile::Fast => ResolvedPhysics {
            profile: ResolvedPhysicsProfile::Fast,
            interior_longwave: InteriorLongwaveModel::StarMeshLinearized293K,
            interior_convection: InteriorConvectionModel::AshraeSimpleFrozen,
            window_interior_convection: WindowInteriorConvectionModel::StaticUFactorFilm,
        },
    }
}

#[test]
fn physics_profile_toml_dwelling_readback_provenance_and_checkpoint_continuation() {
    for profile in [PhysicsProfile::Accurate, PhysicsProfile::Fast] {
        let mut continuous = Dwelling::from_config(dwelling_config(profile, 7))
            .unwrap_or_else(|err| panic!("{profile}: dwelling builds: {err}"));
        assert_eq!(continuous.sim_config().physics_profile, profile);
        assert_eq!(
            continuous.resolved_model().physics,
            expected_physics(profile),
            "{profile}: the resolved read-back names the built solver's effective models"
        );

        for _ in 0..2 {
            continuous.step().expect("pre-checkpoint step");
        }
        let checkpoint = continuous.save_checkpoint().expect("checkpoint saves");
        assert_eq!(checkpoint.physics_profile, profile);
        let header = serde_json::to_value(&checkpoint).expect("checkpoint serializes");
        assert_eq!(header["format_version"], 45);
        assert_eq!(header["physics_profile"], profile.as_str());

        let forward: Vec<_> = (0..2)
            .map(|_| continuous.step().expect("continuous continuation step"))
            .collect();

        let mut restored = Dwelling::from_config(dwelling_config(profile, 7))
            .unwrap_or_else(|err| panic!("{profile}: restore target builds: {err}"));
        restored
            .load_checkpoint(checkpoint.clone())
            .unwrap_or_else(|err| panic!("{profile}: same-profile restore succeeds: {err}"));
        assert_eq!(restored.resolved_model().physics, expected_physics(profile));
        assert_eq!(
            restored
                .save_checkpoint()
                .expect("restored checkpoint saves"),
            checkpoint,
            "{profile}: same-profile restore re-saves the checkpoint bitwise"
        );
        for (index, expected) in forward.iter().enumerate() {
            let actual = restored.step().expect("restored continuation step");
            common::assert_step_bitwise(
                &actual,
                expected,
                &format!("{profile} post-restore step {index}"),
            );
        }

        let mut simulated = Dwelling::from_config(dwelling_config(profile, 7))
            .unwrap_or_else(|err| panic!("{profile}: simulated dwelling builds: {err}"));
        let result = simulated
            .simulate()
            .unwrap_or_else(|err| panic!("{profile}: simulate succeeds: {err}"));
        assert_eq!(
            result.provenance.settings.sim_config.physics_profile, profile,
            "{profile}: run provenance carries the configured profile"
        );
        let provenance_toml = result
            .provenance
            .settings
            .sim_config
            .to_toml()
            .expect("provenance config serializes");
        assert!(
            provenance_toml.contains(&format!("physics_profile = \"{}\"", profile.as_str())),
            "{profile}: provenance config always serializes the explicit profile:\n{provenance_toml}"
        );
    }
}

#[test]
fn physics_profile_toml_dwelling_cross_profile_restore_is_rejected_before_mutation() {
    for (donor_profile, target_profile) in [
        (PhysicsProfile::Accurate, PhysicsProfile::Fast),
        (PhysicsProfile::Fast, PhysicsProfile::Accurate),
    ] {
        let label = format!("{donor_profile}->{target_profile}");
        let mut donor = Dwelling::from_config(dwelling_config(donor_profile, 11))
            .unwrap_or_else(|err| panic!("{label}: donor builds: {err}"));
        for _ in 0..2 {
            donor.step().expect("donor step");
        }
        let checkpoint = donor.save_checkpoint().expect("donor checkpoint saves");
        assert_eq!(checkpoint.physics_profile, donor_profile);

        let mut target = Dwelling::from_config(dwelling_config(target_profile, 11))
            .unwrap_or_else(|err| panic!("{label}: target builds: {err}"));
        target.step().expect("target step");
        let before_checkpoint = target.save_checkpoint().expect("target checkpoints before");
        let before_runtime = target.save_runtime_state();

        let assert_refusal = |err: HaresError, entry: &str| {
            let HaresError::InvalidState(message) = err else {
                panic!("{label}/{entry}: expected HaresError::InvalidState, got: {err:?}");
            };
            assert!(
                message.contains("bldg_id 11")
                    && message.contains(&format!("'{donor_profile}'"))
                    && message.contains(&format!("'{target_profile}'"))
                    && message.contains("save a new checkpoint"),
                "{label}/{entry}: refusal must name bldg_id, both profiles, and remediation; got: \
                 {message}"
            );
        };

        let err = target
            .load_checkpoint(checkpoint.clone())
            .expect_err("cross-profile load must fail");
        assert_refusal(err, "load_checkpoint");
        assert_eq!(
            target
                .save_checkpoint()
                .expect("target checkpoint after refusal"),
            before_checkpoint,
            "{label}: refused load must leave the dwelling unmodified"
        );
        assert_eq!(
            target.save_runtime_state(),
            before_runtime,
            "{label}: refused load must leave the runtime sidecar unmodified"
        );

        let err = target
            .restore_building_state(&checkpoint)
            .expect_err("cross-profile segment continuation must fail");
        assert_refusal(err, "restore_building_state");
        assert_eq!(
            target
                .save_checkpoint()
                .expect("target checkpoint after refusal"),
            before_checkpoint,
            "{label}: refused segment restore must leave the dwelling unmodified"
        );
        assert_eq!(
            target.resolved_model().physics,
            expected_physics(target_profile),
            "{label}: the target keeps its own built physics"
        );
    }
}
