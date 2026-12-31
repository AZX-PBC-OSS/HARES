//! The scenario sample's application: the sampled values land through the
//! EXISTING overrides and patch paths, nothing new.
//!
//! The Override targets' values merge into `DwellingSettings.overrides`
//! (the equipment-keyed map the assembly validates field-by-field with
//! its loud unknown-field rejection, so a sampled value whose target
//! names no real field fails the build at the point the override is
//! applied, before that equipment is constructed or initialized); the
//! Patch targets' values
//! set the HPXML data patches (`HpxmlDataPatches`) the assembly consumes
//! the same way external metadata's patches arrive. The application
//! never invents a second path: a scenario is only a sampler over
//! overrides and patches. The record is checked before anything is
//! applied: a value with no recorded target, a patch target naming an
//! unknown field, or a settings override map (or one of its equipment
//! entries) of another shape is refused naming the object, so a
//! partially applicable record never lands half applied.
//!
//! The overrides land AFTER the assembler's autosizing: an omitted
//! capacity is sized from the resolved inputs first, then the merged
//! config carries the override, so a sampled capacity is the value the
//! equipment initializes with (the autosized value stands only where no
//! override names the field). The patch targets are the other order by
//! design: the assembly reads them while it resolves, so a patched
//! bedroom count feeds the water heater's sizing.

use crate::dwelling::DwellingSettings;
use hares_types::{HaresError, ScenarioSample};

/// Merge `patch` into the overrides map `base`: the sampled equipment's
/// fields overlay the base's (a scenario's declared draw is the applied
/// value), the base's other equipment and fields pass through. Both
/// sides must be JSON objects at every level: a settings override, or
/// one of its equipment entries, of another shape cannot be merged
/// into, and replacing it would silently discard the caller's
/// configuration.
fn merge_overrides(
    base: &mut serde_json::Value,
    patch: &serde_json::Value,
) -> Result<(), HaresError> {
    let base_map = base.as_object_mut().ok_or_else(|| {
        HaresError::Equipment(
            "the settings' overrides are not a JSON object: the scenario's sampled \
             overrides cannot merge into them"
                .to_string(),
        )
    })?;
    let patch_map = patch.as_object().ok_or_else(|| {
        HaresError::Equipment("the scenario's sampled overrides are not a JSON object".to_string())
    })?;
    for (key, value) in patch_map {
        match base_map.get_mut(key) {
            None => {
                base_map.insert(key.clone(), value.clone());
            }
            Some(slot) if slot.is_object() && value.is_object() => {
                merge_overrides(slot, value)?;
            }
            Some(_) => {
                return Err(HaresError::Equipment(format!(
                    "the settings' override entry '{key}' is not a JSON object of fields: \
                     the scenario's sampled overrides cannot merge into it, and replacing \
                     it would silently discard the caller's configuration"
                )));
            }
        }
    }
    Ok(())
}

/// The patches a sample carries, applied to `base`: the sample's fields
/// overlay the base's, every other field passes through. A field the
/// patches do not carry is an error naming it, and `base` is not touched.
fn patches_applied_to(
    base: Option<&hares_input::HpxmlDataPatches>,
    patches: &[(String, f64)],
) -> Result<hares_input::HpxmlDataPatches, HaresError> {
    let mut out = base.cloned().unwrap_or_default();
    for (field, value) in patches {
        match field.as_str() {
            "number_of_bedrooms" => out.number_of_bedrooms = Some(*value),
            // The record's own check refused an unknown field before this
            // runs; this arm is the application's write a new patch field
            // must join as well as the record's table (the two lists' drift
            // is pinned by every_recorded_patch_field_applies), and an error
            // here leaves the caller's patches untouched.
            other => {
                return Err(HaresError::Equipment(format!(
                    "the scenario sample patches the unknown field '{other}': the \
                     patch fields are {}",
                    hares_types::PATCH_FIELDS.join(", ")
                )));
            }
        }
    }
    Ok(out)
}

/// Apply the sample to the settings: the Override targets merge into the
/// settings' overrides map (created when the settings carried none), the
/// Patch targets set the settings' patches (created when the settings
/// carried none). The record carries one value per target, so the values
/// land in declaration order with no field written twice; applying a
/// second record over the first lets the later record's value win at a
/// field both name.
///
/// The record is checked before anything is applied: a value with no
/// recorded target, a repeated value name, two values at one target, an
/// orphan target (a target whose name carries no value), a patch target
/// naming an unknown field, or a settings override map (or one of its
/// equipment entries) of another shape is refused naming the object it
/// cannot apply. A record with several faults names the FIRST the
/// application reaches: the record's own value checks in declaration
/// order (a repeated name at its second occurrence, then a value with no
/// target, then a repeated target at its second value, then an unknown
/// patch field), then the record's orphan targets in the target map's
/// order, then the overrides merge's
/// entries in the map's order. Both new values are
/// built beside the settings and assigned only when both have landed, so a
/// refusal leaves the caller's settings exactly as they were: nothing is
/// applied and then dropped, and no refusal consumes the caller's state.
///
/// # Errors
///
/// [`HaresError`] naming the value, name, target, field or override map
/// the record cannot apply.
pub fn apply_sample(
    sample: &ScenarioSample,
    settings: &mut DwellingSettings,
) -> Result<(), HaresError> {
    sample.validate_application()?;
    let overrides = sample.overrides_json();
    let merged = if overrides.as_object().is_some_and(|map| !map.is_empty()) {
        // The merge works on a copy: a refused record must not touch the
        // settings.
        let mut merged = settings.overrides.clone().unwrap_or(serde_json::json!({}));
        merge_overrides(&mut merged, &overrides)?;
        Some(merged)
    } else {
        None
    };
    let patches = sample.patches();
    let applied_patches = if patches.is_empty() {
        None
    } else {
        Some(patches_applied_to(settings.patches.as_ref(), &patches)?)
    };
    if let Some(merged) = merged {
        settings.overrides = Some(merged);
    }
    if let Some(applied_patches) = applied_patches {
        settings.patches = Some(applied_patches);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwelling::{Dwelling, DwellingConfig};
    use chrono::TimeZone;
    use hares_input::SimulationConfig;
    use hares_types::{ScenarioSpec, ScenarioUnit};
    use std::path::PathBuf;

    fn test_sim_config() -> SimulationConfig {
        SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: None,
            scenario_seed: None,
            schedule_diversity: Default::default(),
            start_time: chrono::FixedOffset::east_opt(0)
                .expect("offset")
                .with_ymd_and_hms(2023, 1, 1, 0, 0, 0)
                .single()
                .expect("start"),
            duration: chrono::Duration::hours(24),
            time_res: chrono::Duration::seconds(3600),
            reports: Vec::new(),
            diagnostics: false,
            metrics: false,
            output_chunk_size: 1024,
            setpoint_deadband_c: None,
            master_seed: 0,
            civil_timezone: None,
            site_location: Default::default(),
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: Default::default(),
            first_hour_interpolation: Default::default(),
            weather_year: Default::default(),
            warmup: hares_input::Warmup::Disabled,
            strict_envelope_lut: false,
            physics_profile: hares_input::PhysicsProfile::default(),
        }
    }

    fn project_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates dir")
            .parent()
            .expect("repo root")
            .to_path_buf()
    }

    /// A sample whose recorded patch target names a field the patches do
    /// not carry is refused with the field's name, not applied as an
    /// empty patch set. The record is deserialized, the shape a manifest
    /// written by a hand-edited or older spec arrives in.
    #[test]
    fn an_unknown_patch_field_is_refused_naming_it() {
        let sample: ScenarioSample = serde_json::from_value(serde_json::json!({
            "scenario_id": 1,
            "bldg_id": 7,
            "values": [{"name": "bedrooms", "value": 3.0, "unit": "count"}],
            "targets": {"bedrooms": {"patch": {"field": "not_a_patch_field"}}}
        }))
        .expect("the record parses");
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        let err = apply_sample(&sample, &mut settings)
            .expect_err("an unknown patch field must be refused");
        assert!(
            err.to_string().contains("not_a_patch_field"),
            "the error must name the field: {err}"
        );
        assert!(
            settings.patches.is_none(),
            "the refused record must not touch the settings"
        );
    }

    /// A value with no recorded target cannot be applied anywhere: the
    /// application refuses the whole record naming the parameter rather
    /// than applying its siblings and dropping it (a record written
    /// before the target map existed deserializes with an empty map).
    #[test]
    fn a_value_without_a_target_is_refused_naming_it() {
        let sample: ScenarioSample = serde_json::from_value(serde_json::json!({
            "scenario_id": 1,
            "bldg_id": 7,
            "values": [
                {"name": "bedrooms", "value": 3.0, "unit": "count"},
                {"name": "orphan", "value": 5.0, "unit": "W"}
            ],
            "targets": {"bedrooms": {"patch": {"field": "number_of_bedrooms"}}}
        }))
        .expect("the record parses");
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        let err = apply_sample(&sample, &mut settings)
            .expect_err("a value with no target must be refused");
        assert!(
            err.to_string().contains("orphan"),
            "the error must name the value with no target: {err}"
        );
        assert!(
            settings.patches.is_none(),
            "the refused record must not apply its targeted sibling either"
        );
    }

    /// A record with more than one fault names the FIRST fault the
    /// application reaches, in the values' declaration order, and applies
    /// nothing: the caller fixes the named fault and the next attempt
    /// names the next. The value checks run before the overrides merge, so
    /// a record's own faults are named before the settings' shape is
    /// examined.
    #[test]
    fn a_record_with_two_faults_names_the_first_in_declaration_order() {
        let record = |values: serde_json::Value| -> ScenarioSample {
            serde_json::from_value(serde_json::json!({
                "scenario_id": 1,
                "bldg_id": 7,
                "values": values,
                "targets": {
                    "bedrooms": {"patch": {"field": "not_a_patch_field"}}
                }
            }))
            .expect("the record parses")
        };

        // The untargeted value first: it is the fault named.
        let sample = record(serde_json::json!([
            {"name": "orphan", "value": 5.0, "unit": "W"},
            {"name": "bedrooms", "value": 3.0, "unit": "count"}
        ]));
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        let err = apply_sample(&sample, &mut settings)
            .expect_err("a record with two faults must be refused");
        assert!(
            err.to_string().contains("orphan"),
            "the first fault in declaration order is the untargeted value: {err}"
        );
        assert_eq!(
            settings.overrides, None,
            "the refused record must not apply anything"
        );
        assert!(settings.patches.is_none());

        // The unknown patch field first: it is the fault named.
        let sample = record(serde_json::json!([
            {"name": "bedrooms", "value": 3.0, "unit": "count"},
            {"name": "orphan", "value": 5.0, "unit": "W"}
        ]));
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        let err = apply_sample(&sample, &mut settings)
            .expect_err("a record with two faults must be refused");
        assert!(
            err.to_string().contains("not_a_patch_field"),
            "the first fault in declaration order is the unknown patch field: {err}"
        );
        assert_eq!(settings.overrides, None);
        assert!(settings.patches.is_none());
    }

    /// The application is all-or-nothing across the two channels: a
    /// record whose override target is valid and whose patch target names
    /// an unknown field applies NEITHER (the merge lands no field, the
    /// patches keep the caller's), so a record is never half applied.
    #[test]
    fn a_refused_record_applies_neither_channel() {
        let sample: ScenarioSample = serde_json::from_value(serde_json::json!({
            "scenario_id": 1,
            "bldg_id": 7,
            "values": [
                {"name": "mel_multiplier", "value": 0.75, "unit": "fraction"},
                {"name": "bedrooms", "value": 3.0, "unit": "count"}
            ],
            "targets": {
                "mel_multiplier": {"override": {"equipment": "MELs", "field": "usage_multiplier"}},
                "bedrooms": {"patch": {"field": "not_a_patch_field"}}
            }
        }))
        .expect("the record parses");
        let base_overrides = serde_json::json!({"Occupancy": {"number_of_occupants": 3.0}});
        let mut settings = DwellingSettings::new(
            test_sim_config(),
            Some(base_overrides.clone()),
            7,
            Some(hares_input::HpxmlDataPatches {
                number_of_bedrooms: Some(2.0),
            }),
        );
        let err = apply_sample(&sample, &mut settings).expect_err(
            "the unknown patch field must refuse the record before its valid override lands",
        );
        assert!(
            err.to_string().contains("not_a_patch_field"),
            "the error must name the field: {err}"
        );
        assert_eq!(
            settings.overrides.as_ref(),
            Some(&base_overrides),
            "the refused record must not apply its valid override either"
        );
        assert_eq!(
            settings.patches.as_ref().and_then(|p| p.number_of_bedrooms),
            Some(2.0),
            "the refused record must leave the caller's patches untouched"
        );
    }

    /// A settings override map of another shape cannot be merged into,
    /// and replacing it would discard the caller's configuration: the
    /// application refuses it naming the map.
    #[test]
    fn a_non_object_override_map_is_refused_naming_it() {
        let spec = ScenarioSpec {
            name: "non-object".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "wh_capacity".to_string(),
                unit: ScenarioUnit::W,
                target: hares_types::ScenarioTarget::Override {
                    equipment: "Electric Resistance Water Heater".to_string(),
                    field: "heating_capacity_w".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Uniform {
                    low: 4000.0,
                    high: 6000.0,
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let mut settings = DwellingSettings::new(
            test_sim_config(),
            Some(serde_json::json!("not a map")),
            7,
            None,
        );
        let err = apply_sample(&sample, &mut settings)
            .expect_err("a non-object override map must be refused");
        assert!(
            err.to_string().contains("overrides"),
            "the error must name the settings' overrides: {err}"
        );
        assert_eq!(
            settings.overrides.as_ref(),
            Some(&serde_json::json!("not a map")),
            "the refused record must not touch the settings"
        );
    }

    /// A base override ENTRY of another shape (a bare value where the
    /// sampled layer needs an object of fields) is refused naming the
    /// entry: replacing it would silently repair configuration the
    /// assembly rejects, the same silent-clobber class the top-level
    /// map's refusal covers, one level down.
    #[test]
    fn a_non_object_override_entry_is_refused_naming_it() {
        let spec = ScenarioSpec {
            name: "entry-shape".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "mel_multiplier".to_string(),
                unit: ScenarioUnit::Fraction,
                target: hares_types::ScenarioTarget::Override {
                    equipment: "MELs".to_string(),
                    field: "usage_multiplier".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Uniform {
                    low: 0.7,
                    high: 1.3,
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let mut settings = DwellingSettings::new(
            test_sim_config(),
            Some(serde_json::json!({"MELs": 3.0})),
            7,
            None,
        );
        let err = apply_sample(&sample, &mut settings).expect_err(
            "a base override entry the sampled layer cannot merge into must be refused",
        );
        assert!(
            err.to_string().contains("MELs"),
            "the error must name the entry: {err}"
        );
        assert_eq!(
            settings.overrides.as_ref(),
            Some(&serde_json::json!({"MELs": 3.0})),
            "the refused record must not touch the settings"
        );
    }

    /// Every patch field the record's table names applies: the table
    /// (`hares_types::PATCH_FIELDS`) and this module's application match are
    /// one contract, so a field the assembly can carry but this module
    /// fails to write (or the reverse) fails here rather than at a user's
    /// build. The struct's own field list is pinned against the table in
    /// hares-input (`the_scenario_patch_fields_are_this_structs_fields`).
    #[test]
    fn every_recorded_patch_field_applies() {
        for field in hares_types::PATCH_FIELDS {
            let sample: ScenarioSample = serde_json::from_value(serde_json::json!({
                "scenario_id": 1,
                "bldg_id": 7,
                "values": [{"name": "patch_value", "value": 3.0, "unit": "count"}],
                "targets": {"patch_value": {"patch": {"field": field}}}
            }))
            .expect("the record parses");
            let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
            apply_sample(&sample, &mut settings)
                .unwrap_or_else(|err| panic!("the patch field '{field}' must apply: {err}"));
            assert!(
                settings.patches.is_some(),
                "the patch field '{field}' must land in the settings"
            );
        }
    }

    /// The hand-written record's extra fault classes refuse at the
    /// application with the settings untouched: a repeated value name
    /// (the duplicates would apply last wins) and a target whose name
    /// carries no value (the orphan would be silently ignored). The
    /// sampler produces neither shape; a hand-edited manifest
    /// deserializing to either is the record's own check refusing, before
    /// anything is applied.
    #[test]
    fn a_hand_written_records_duplicate_name_and_orphan_target_are_refused() {
        let duplicate: ScenarioSample = serde_json::from_value(serde_json::json!({
            "scenario_id": 1,
            "bldg_id": 7,
            "values": [
                {"name": "bedrooms", "value": 3.0, "unit": "count"},
                {"name": "bedrooms", "value": 4.0, "unit": "count"}
            ],
            "targets": {"bedrooms": {"patch": {"field": "number_of_bedrooms"}}}
        }))
        .expect("the record parses");
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        let err = apply_sample(&duplicate, &mut settings)
            .expect_err("a repeated value name must be refused");
        assert!(
            err.to_string().contains("bedrooms") && err.to_string().contains("repeats"),
            "the error must name the repeated value: {err}"
        );
        assert!(
            settings.patches.is_none() && settings.overrides.is_none(),
            "the refused record must not touch the settings"
        );

        let orphan: ScenarioSample = serde_json::from_value(serde_json::json!({
            "scenario_id": 1,
            "bldg_id": 7,
            "values": [{"name": "bedrooms", "value": 3.0, "unit": "count"}],
            "targets": {
                "bedrooms": {"patch": {"field": "number_of_bedrooms"}},
                "ghost": {"override": {"equipment": "MELs", "field": "usage_multiplier"}}
            }
        }))
        .expect("the record parses");
        let err = apply_sample(&orphan, &mut settings)
            .expect_err("a target with no value must be refused");
        assert!(
            err.to_string().contains("ghost"),
            "the error must name the orphan target: {err}"
        );
        assert!(
            settings.patches.is_none() && settings.overrides.is_none(),
            "the refused record must not touch the settings"
        );
    }

    /// Two values at one application target would apply last wins, the
    /// earlier value dropped silently (the target is the overrides map's
    /// key): the application refuses the record naming both values and
    /// leaves the settings exactly as they were. The sampler cannot
    /// produce the shape (the spec's validation refuses two parameters at
    /// one target); a hand-written record can.
    #[test]
    fn two_values_at_one_target_are_refused_at_the_application() {
        let sample: ScenarioSample = serde_json::from_value(serde_json::json!({
            "scenario_id": 1,
            "bldg_id": 7,
            "values": [
                {"name": "a", "value": 0.8, "unit": "fraction"},
                {"name": "b", "value": 1.2, "unit": "fraction"}
            ],
            "targets": {
                "a": {"override": {"equipment": "MELs", "field": "usage_multiplier"}},
                "b": {"override": {"equipment": "MELs", "field": "usage_multiplier"}}
            }
        }))
        .expect("the record parses");
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        let err = apply_sample(&sample, &mut settings)
            .expect_err("two values at one target must be refused");
        assert!(
            err.to_string().contains("'a'") && err.to_string().contains("'b'"),
            "the error must name both values: {err}"
        );
        assert!(
            settings.overrides.is_none() && settings.patches.is_none(),
            "the refused record must not touch the settings"
        );
    }

    /// The apply helper's contract: the override targets merge into the
    /// settings' overrides map, the patch targets set the patches, and
    /// both land when the settings carried neither.
    #[test]
    fn apply_merges_overrides_and_patches() {
        let spec = ScenarioSpec {
            name: "apply".to_string(),
            parameters: vec![
                hares_types::ScenarioParameter {
                    name: "wh_capacity".to_string(),
                    unit: ScenarioUnit::W,
                    target: hares_types::ScenarioTarget::Override {
                        equipment: "Electric Resistance Water Heater".to_string(),
                        field: "heating_capacity_w".to_string(),
                    },
                    distribution: hares_types::ScenarioDistribution::Uniform {
                        low: 4000.0,
                        high: 6000.0,
                    },
                    correlation: None,
                },
                hares_types::ScenarioParameter {
                    name: "bedrooms".to_string(),
                    unit: ScenarioUnit::Count,
                    target: hares_types::ScenarioTarget::Patch {
                        field: "number_of_bedrooms".to_string(),
                    },
                    distribution: hares_types::ScenarioDistribution::Uniform {
                        low: 2.0,
                        high: 5.0,
                    },
                    correlation: None,
                },
            ],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let mut settings = DwellingSettings::new(
            test_sim_config(),
            Some(serde_json::json!({"Occupancy": {"number_of_occupants": 3.0}})),
            7,
            None,
        );
        apply_sample(&sample, &mut settings).expect("the sample applies");
        let overrides = settings.overrides.expect("the overrides land");
        let map = overrides.as_object().expect("the overrides map");
        assert!(
            map.contains_key("Occupancy"),
            "the base's own overrides pass through"
        );
        let wh = map
            .get("Electric Resistance Water Heater")
            .and_then(|v| v.as_object())
            .expect("the sampled equipment's layer lands");
        let sampled = sample.values[0].value;
        assert_eq!(
            wh.get("heating_capacity_w").and_then(|v| v.as_f64()),
            Some(sampled),
            "the sampled value lands exactly"
        );
        let patches = settings.patches.expect("the patches land");
        assert_eq!(
            patches.number_of_bedrooms,
            Some(sample.values[1].value),
            "the patch target lands exactly"
        );
    }

    /// A sampled override whose target names no field the equipment's
    /// config carries fails the build at the override, naming the field:
    /// the scenario's application is the existing override path, so the
    /// assembly's own rejection is the loud error a scenario author sees.
    #[test]
    fn an_override_target_naming_no_field_fails_the_build() {
        let spec = ScenarioSpec {
            name: "unknown-field".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "capacity".to_string(),
                unit: ScenarioUnit::W,
                target: hares_types::ScenarioTarget::Override {
                    equipment: "Electric Resistance Water Heater".to_string(),
                    field: "no_such_field".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Uniform {
                    low: 4000.0,
                    high: 6000.0,
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the sample applies");
        let config = DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let err = match Dwelling::from_config(config) {
            Ok(_) => panic!("an override field the equipment cannot take must fail the build"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("no_such_field"),
            "the error must name the unknown field: {err}"
        );
    }

    /// The acceptance round-trip: the sampled values land in the typed
    /// config each target NAMES. The override targets' values are read
    /// back from the built dwelling's resolved model (the water heater's
    /// setpoint AND its heating capacity resolve the sampled values bit
    /// for bit); the patch target's value is read back from the settings
    /// the build consumed (the patches the assembly's occupancy
    /// derivation feeds). The capacity channel is the field the
    /// dwelling's own capacity API names, so an accepted override of it
    /// must be the resolved element power, not a value an alias shadows.
    #[test]
    fn sampled_values_reach_the_typed_configs_they_name() {
        let spec = ScenarioSpec {
            name: "round-trip".to_string(),
            parameters: vec![
                hares_types::ScenarioParameter {
                    name: "wh_setpoint".to_string(),
                    unit: ScenarioUnit::C,
                    target: hares_types::ScenarioTarget::Override {
                        equipment: "Electric Resistance Water Heater".to_string(),
                        field: "setpoint_c".to_string(),
                    },
                    distribution: hares_types::ScenarioDistribution::Uniform {
                        low: 45.0,
                        high: 60.0,
                    },
                    correlation: None,
                },
                hares_types::ScenarioParameter {
                    name: "wh_capacity".to_string(),
                    unit: ScenarioUnit::W,
                    target: hares_types::ScenarioTarget::Override {
                        equipment: "Electric Resistance Water Heater".to_string(),
                        field: "heating_capacity_w".to_string(),
                    },
                    // A one-value discrete makes the sampled capacity an
                    // exact literal, so the bitwise comparison below can
                    // never pass by the draw landing on the resolved
                    // default by chance.
                    distribution: hares_types::ScenarioDistribution::Discrete {
                        values: vec![4_737.12],
                        weights: vec![1.0],
                    },
                    correlation: None,
                },
                hares_types::ScenarioParameter {
                    name: "bedrooms".to_string(),
                    unit: ScenarioUnit::Count,
                    target: hares_types::ScenarioTarget::Patch {
                        field: "number_of_bedrooms".to_string(),
                    },
                    distribution: hares_types::ScenarioDistribution::Uniform {
                        low: 1.0,
                        high: 5.0,
                    },
                    correlation: None,
                },
            ],
        };
        let sample = spec.sample(42, 3, 7).expect("the sample draws");
        let sampled = |name: &str| {
            sample
                .values
                .iter()
                .find(|value| value.name == name)
                .unwrap_or_else(|| panic!("the sample carries '{name}'"))
                .value
        };
        let sampled_setpoint = sampled("wh_setpoint");
        let sampled_capacity = sampled("wh_capacity");
        let sampled_bedrooms = sampled("bedrooms");

        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the sample applies");
        let config = DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let dwelling = Dwelling::from_config(config).expect("the scenario dwelling builds");
        let resolved = dwelling.resolved_model();
        let wh = resolved
            .equipment
            .iter()
            .find(|eq| eq.name == "Electric Resistance Water Heater")
            .expect("the water heater resolves");
        let parameter = |name: &str| {
            wh.parameters
                .iter()
                .find(|p| p.name == name)
                .unwrap_or_else(|| panic!("the water heater resolves its {name}"))
                .value
        };
        assert_eq!(
            parameter("setpoint_c"),
            sampled_setpoint,
            "the sampled setpoint must reach the water heater's typed config \
             bit for bit"
        );
        assert_eq!(
            parameter("heating_capacity_w"),
            sampled_capacity,
            "the sampled capacity must reach the water heater's typed config \
             bit for bit: the resolved element power is the accepted override"
        );
        // The patch target: the settings the build consumed carried the
        // sampled bedroom count (the occupancy derivation's own input).
        // The dwelling's own settings read-back is the build's record.
        let built_settings = dwelling.blueprint().settings();
        assert_eq!(
            built_settings
                .patches
                .as_ref()
                .and_then(|p| p.number_of_bedrooms),
            Some(sampled_bedrooms),
            "the sampled bedroom count must reach the patches the build consumed"
        );
    }

    /// A correlated pair's two sampled values land on the two loads the
    /// spec names, read back from the resolved model bit for bit: the
    /// sampler's correlation is a statement about the values the
    /// application must then carry, so the pair's joint effect is
    /// witnessed on the built dwelling, not on the sample alone. The
    /// members are the two loads' usage multipliers (the two loads the
    /// wildcard witness beside this one proves read the field), and the
    /// two values are distinct, so the pin cannot pass by both targets
    /// resolving one value.
    #[test]
    fn a_correlated_pair_reaches_the_two_loads_it_names() {
        let member = |name: &str, load: &str, distribution: hares_types::ScenarioDistribution| {
            hares_types::ScenarioParameter {
                name: name.to_string(),
                unit: ScenarioUnit::Fraction,
                target: hares_types::ScenarioTarget::Override {
                    equipment: load.to_string(),
                    field: "usage_multiplier".to_string(),
                },
                distribution,
                correlation: Some(hares_types::ScenarioCorrelation {
                    group: "load".to_string(),
                    rho: 0.9,
                }),
            }
        };
        let spec = ScenarioSpec {
            name: "correlated-pair".to_string(),
            parameters: vec![
                member(
                    "mels",
                    "MELs",
                    hares_types::ScenarioDistribution::LogNormal {
                        mu: 0.0,
                        sigma: 0.25,
                    },
                ),
                member(
                    "tv",
                    "TV",
                    hares_types::ScenarioDistribution::Triangular {
                        min: 0.5,
                        mode: 1.0,
                        max: 1.5,
                    },
                ),
            ],
        };
        let sample = spec.sample(42, 5, 7).expect("the pair samples");
        let sampled = |name: &str| {
            sample
                .values
                .iter()
                .find(|value| value.name == name)
                .unwrap_or_else(|| panic!("the sample carries '{name}'"))
                .value
        };
        let (mels, tv) = (sampled("mels"), sampled("tv"));
        assert_ne!(
            mels, tv,
            "the copula draws two values: a pair that sampled one value \
             twice would not exercise the two-load application"
        );
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the pair applies");
        let config = DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let dwelling = Dwelling::from_config(config).expect("the scenario dwelling builds");
        let resolved = dwelling.resolved_model();
        let multiplier = |load: &str| {
            resolved
                .equipment
                .iter()
                .find(|eq| eq.name == load)
                .unwrap_or_else(|| panic!("the dwelling resolves its {load} load"))
                .parameters
                .iter()
                .find(|p| p.name == "usage_multiplier")
                .unwrap_or_else(|| panic!("the {load} load resolves its usage_multiplier"))
                .value
        };
        assert_eq!(
            multiplier("MELs"),
            mels,
            "the pair's MELs value must reach the MELs load bit for bit"
        );
        assert_eq!(
            multiplier("TV"),
            tv,
            "the pair's TV value must reach the TV load bit for bit"
        );
    }

    /// The wildcard spelling of a capacity reaches the equipment that
    /// reads the field: the resistance water heater's config carries
    /// `heating_capacity_w`, so the wildcard is admitted on this home and
    /// its value must resolve on the water heater. Accepted and silently
    /// dropped is the class the application refuses.
    #[test]
    fn a_wildcard_capacity_reaches_the_water_heater_that_reads_it() {
        let spec = ScenarioSpec {
            name: "wildcard-capacity".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "capacity".to_string(),
                unit: ScenarioUnit::W,
                target: hares_types::ScenarioTarget::Override {
                    equipment: "all".to_string(),
                    field: "heating_capacity_w".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Discrete {
                    values: vec![3_000.0],
                    weights: vec![1.0],
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let sampled = sample.values[0].value;
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the sample applies");
        let config = DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let dwelling = Dwelling::from_config(config).expect("the scenario dwelling builds");
        let resolved = dwelling.resolved_model();
        let wh = resolved
            .equipment
            .iter()
            .find(|eq| eq.name == "Electric Resistance Water Heater")
            .expect("the water heater resolves");
        let capacity = wh
            .parameters
            .iter()
            .find(|p| p.name == "heating_capacity_w")
            .expect("the water heater resolves its heating capacity");
        assert_eq!(
            capacity.value, sampled,
            "the wildcard's sampled capacity must reach the water heater that \
             reads the field bit for bit"
        );
    }

    /// An autosized resistance water heater's capacity override reaches the
    /// model: the post-autosize rebuild builds the typed config from the
    /// raw parameters, and folding the sized capacity into
    /// `element_power_w` (the channel the init reads ahead of
    /// `heating_capacity_w`) would give the alias precedence and silently
    /// drop an override of the capacity field on every home the autosizer
    /// sized. The control build pins the sized value as distinct, so the
    /// override comparison cannot pass by the draw landing on it by chance.
    #[test]
    fn a_capacity_override_reaches_an_autosized_water_heater() {
        let spec = ScenarioSpec {
            name: "autosized-capacity".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "capacity".to_string(),
                unit: ScenarioUnit::W,
                target: hares_types::ScenarioTarget::Override {
                    equipment: "Electric Resistance Water Heater".to_string(),
                    field: "heating_capacity_w".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Discrete {
                    values: vec![4_737.12],
                    weights: vec![1.0],
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let sampled = sample.values[0].value;

        let dwelling_config = |settings: DwellingSettings| DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root()
                    .join("tests/fixtures/hpxml/ochre_samples/base-water-heater-autosize.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let control = Dwelling::from_config(dwelling_config(DwellingSettings::new(
            test_sim_config(),
            None,
            7,
            None,
        )))
        .expect("the control dwelling builds");
        let resolved_capacity = |dwelling: &Dwelling| {
            dwelling
                .resolved_model()
                .equipment
                .iter()
                .find(|eq| eq.name == "Electric Resistance Water Heater")
                .unwrap_or_else(|| panic!("the water heater resolves"))
                .parameters
                .iter()
                .find(|p| p.name == "heating_capacity_w")
                .unwrap_or_else(|| panic!("the water heater resolves its heating capacity"))
                .value
        };
        let sized_capacity = resolved_capacity(&control);
        assert_ne!(
            sized_capacity, sampled,
            "the autosized capacity must differ from the sampled override, or \
             the comparison below cannot prove the override applied"
        );

        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the sample applies");
        let dwelling =
            Dwelling::from_config(dwelling_config(settings)).expect("the scenario dwelling builds");
        assert_eq!(
            resolved_capacity(&dwelling),
            sampled,
            "the sampled capacity must reach the autosized water heater bit \
             for bit: the resolved element power is the accepted override"
        );
    }

    /// The reserved `envelope` target is part of the scenario's overridable
    /// surface: it is not an equipment (the assembly's equipment-key walk
    /// skips the reserved key), so the equipment round-trips above do not
    /// cover it. A sampled `opaque_r_scale` of exactly 2.0 lands in the
    /// settings' overrides under the reserved key and reaches the assembled
    /// layers: an opaque layer's resistance doubles against the control
    /// build's, which is the application's own proof.
    #[test]
    fn a_sampled_envelope_scale_reaches_the_assembled_layers() {
        let spec = ScenarioSpec {
            name: "envelope".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "r_scale".to_string(),
                unit: ScenarioUnit::Fraction,
                target: hares_types::ScenarioTarget::Override {
                    equipment: "envelope".to_string(),
                    field: "opaque_r_scale".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Discrete {
                    values: vec![2.0],
                    weights: vec![1.0],
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        assert_eq!(
            sample.values[0].value, 2.0,
            "the discrete draw is the scale the layer comparison reads"
        );
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the envelope sample applies");
        let config_for = |settings: DwellingSettings| DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let scaled =
            Dwelling::from_config(config_for(settings)).expect("the scaled dwelling builds");
        let control = Dwelling::from_config(config_for(DwellingSettings::new(
            test_sim_config(),
            None,
            7,
            None,
        )))
        .expect("the control dwelling builds");
        // The first wall's first layer, in the fixture's own boundary order:
        // the same layer on both builds, so the resistance ratio is the
        // applied scale and nothing else.
        let first_wall_layer_r = |dwelling: &Dwelling| -> f64 {
            dwelling
                .resolved_model()
                .boundaries
                .iter()
                .filter(|boundary| boundary.kind == hares_input::hpxml::BoundaryType::Wall)
                .flat_map(|boundary| boundary.layers.iter())
                .map(|layer| layer.r_m2k_w)
                .next()
                .expect("the fixture's first wall carries a layer")
        };
        let control_r = first_wall_layer_r(&control);
        let scaled_r = first_wall_layer_r(&scaled);
        assert!(
            scaled_r > control_r,
            "the sampled envelope scale must reach the layer: {scaled_r} is not above \
             the control's {control_r}"
        );
        assert!(
            (scaled_r - 2.0 * control_r).abs() <= 1e-12 * control_r,
            "the sampled scale 2.0 must double the layer's resistance: {scaled_r} \
             against the control's {control_r}"
        );
    }

    /// A sampled value targeted at the reserved `natural_ventilation` override
    /// reaches the assembled policy, read back through the resolved model.
    #[test]
    fn a_sampled_natural_ventilation_override_reaches_the_assembled_policy() {
        let spec = ScenarioSpec {
            name: "natural_ventilation".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "open_fraction".to_string(),
                unit: ScenarioUnit::Fraction,
                target: hares_types::ScenarioTarget::Override {
                    equipment: hares_input::NATURAL_VENTILATION_OVERRIDE_KEY.to_string(),
                    field: "open_fraction".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Discrete {
                    values: vec![0.5],
                    weights: vec![1.0],
                },
                correlation: None,
            }],
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the natural-ventilation sample applies");
        let config_for = |settings: DwellingSettings| DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let dwelling =
            Dwelling::from_config(config_for(settings)).expect("the sampled dwelling builds");
        let nv = dwelling
            .resolved_model()
            .natural_ventilation
            .as_ref()
            .expect("the base fixture declares operable windows");
        assert_eq!(
            nv.open_fraction, 0.5,
            "the sampled open fraction reaches the assembled policy"
        );
    }

    /// The wildcard override's round-trip: a sampled value whose target
    /// is the wildcard (`all` or `*`, the overrides map's
    /// pattern-matching keys) lands in every equipment that reads the
    /// field, read back from the built dwelling's resolved model bit
    /// for bit, the same pin the direct path's witness holds. The
    /// mutation proof rides with it: a second draw's different value
    /// flips the resolved multiplier, so the pin is coupled to the
    /// sample and a wiring that dropped the application would fail the
    /// bitwise comparison.
    #[test]
    fn a_wildcard_override_sample_reaches_the_equipment_that_reads_it() {
        let spec_for = |wildcard: &str| ScenarioSpec {
            name: "wildcard".to_string(),
            parameters: vec![hares_types::ScenarioParameter {
                name: "load_multiplier".to_string(),
                unit: ScenarioUnit::Fraction,
                target: hares_types::ScenarioTarget::Override {
                    equipment: wildcard.to_string(),
                    field: "usage_multiplier".to_string(),
                },
                distribution: hares_types::ScenarioDistribution::Uniform {
                    low: 0.7,
                    high: 1.3,
                },
                correlation: None,
            }],
        };
        let config_for = |settings: DwellingSettings| DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/BEopt_example_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        // The multiplier the built load resolves: base.xml's two plug
        // loads ("MELs" and "TV") are raw-parameter loads that read the
        // wildcard's field, so the wildcard's reach is two equipment.
        let resolved_multiplier = |dwelling: &Dwelling, load: &str| {
            let resolved = dwelling.resolved_model();
            let eq = resolved
                .equipment
                .iter()
                .find(|eq| eq.name == load)
                .unwrap_or_else(|| panic!("the dwelling resolves its {load} load"));
            eq.parameters
                .iter()
                .find(|p| p.name == "usage_multiplier")
                .unwrap_or_else(|| panic!("the {load} load resolves its usage_multiplier"))
                .value
        };
        for wildcard in ["all", "*"] {
            let spec = spec_for(wildcard);
            let sample = spec.sample(42, 3, 7).expect("the sample draws");
            let sampled = sample.values[0].value;
            let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
            apply_sample(&sample, &mut settings).expect("the sample applies");
            let dwelling =
                Dwelling::from_config(config_for(settings)).expect("the scenario dwelling builds");
            for load in ["MELs", "TV"] {
                assert_eq!(
                    resolved_multiplier(&dwelling, load),
                    sampled,
                    "the sampled multiplier must reach the {load} load bit for \
                     bit through the '{wildcard}' override"
                );
            }
        }
        // The mutation proof, on the 'all' spelling: scenario 4's draw
        // differs from scenario 3's, and the resolved multiplier flips
        // with it.
        let spec = spec_for("all");
        let sampled = spec.sample(42, 3, 7).expect("the sample draws").values[0].value;
        let perturbed = spec
            .sample(42, 4, 7)
            .expect("the perturbed sample draws")
            .values[0]
            .value;
        assert!(
            perturbed != sampled,
            "the perturbed draw must differ from the base draw for the flip \
             to be observable"
        );
        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(
            &spec.sample(42, 4, 7).expect("the perturbed sample draws"),
            &mut settings,
        )
        .expect("the perturbed sample applies");
        let dwelling =
            Dwelling::from_config(config_for(settings)).expect("the perturbed dwelling builds");
        assert_eq!(
            resolved_multiplier(&dwelling, "MELs"),
            perturbed,
            "the perturbed sample's resolved multiplier must flip with it"
        );
    }

    /// A scenario `usage_multiplier` override reaches the stepped draw, not
    /// only `resolved_parameters()`: base.xml's two plug loads ("MELs" and
    /// "TV") read their per-step fraction from the schedule's
    /// `plug_loads_other` and `plug_loads_tv` columns, and a sampled
    /// multiplier of 2.0 must scale each load's stepped electric power by
    /// exactly that factor against a control dwelling whose loads resolve at
    /// 1.0. The resolved-parameter round-trips beside this test prove the
    /// sampled value lands in the config; this one proves it lands in the
    /// power the engine actually draws.
    #[test]
    fn a_scenario_multiplier_override_scales_csv_backed_plug_load_power() {
        let spec = ScenarioSpec {
            name: "plug-load-multiplier".to_string(),
            parameters: ["MELs", "TV"]
                .iter()
                .map(|load| hares_types::ScenarioParameter {
                    name: format!("{}_multiplier", load.to_ascii_lowercase()),
                    unit: ScenarioUnit::Fraction,
                    target: hares_types::ScenarioTarget::Override {
                        equipment: (*load).to_string(),
                        field: "usage_multiplier".to_string(),
                    },
                    distribution: hares_types::ScenarioDistribution::Discrete {
                        values: vec![2.0],
                        weights: vec![1.0],
                    },
                    correlation: None,
                })
                .collect(),
        };
        let sample = spec.sample(42, 1, 7).expect("the sample draws");

        let config_for = |settings: DwellingSettings| DwellingConfig {
            hpxml: hares_input::InputSource::Path(
                project_root().join("tests/fixtures/hpxml/ochre_samples/base.xml"),
            ),
            // This schedule carries `plug_loads_other` and `plug_loads_tv`, so
            // the fixture's MELs and TV loads resolve to those CSV columns
            // rather than to a default profile.
            schedule: Some(hares_input::InputSource::Path(
                project_root().join("data/examples/bldg0112631_schedule.csv"),
            )),
            weather: hares_input::WeatherInput::Path(
                project_root().join("data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw"),
            ),
            defaults: hares_input::DefaultsSource::directory(
                project_root().join("python/hares/defaults"),
            ),
            settings,
            zone_manifest: None,
        };
        let electric_w = |dwelling: &Dwelling, load: &str| -> f64 {
            let output = dwelling
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == load)
                .unwrap_or_else(|| panic!("the dwelling resolves its {load} load"))
                .core_output();
            match output.flows.electric_w {
                Some(hares_types::ElectricPower::Consumption(watts)) => watts,
                other => panic!(
                    "the {load} load must publish an electric consumption in watts, got {other:?}"
                ),
            }
        };

        let mut control = Dwelling::from_config(config_for(DwellingSettings::new(
            test_sim_config(),
            None,
            7,
            None,
        )))
        .expect("the control dwelling builds");
        // The CSV-backed premise: the fixture's schedule carries the
        // `plug_loads_other` and `plug_loads_tv` columns the resolver maps to
        // the MELs and TV loads, so both loads resolve to a CSV column rather
        // than to a default profile. The schedule is the resampled one the
        // blueprint froze before injection appended its derived columns.
        {
            let schedule = control.blueprint().resampled_schedule();
            for column in ["plug_loads_other", "plug_loads_tv"] {
                assert!(
                    schedule.column_index.contains_key(column),
                    "the fixture schedule must carry the '{column}' column for the load to \
                     resolve its fraction from the CSV"
                );
            }
        }
        for load in ["MELs", "TV"] {
            let equipment = control
                .equipment()
                .iter()
                .find(|eq| eq.descriptor().name == load)
                .unwrap_or_else(|| panic!("the control dwelling resolves its {load} load"));
            assert!(
                matches!(
                    equipment.expected_mean_power_w(),
                    Some(hares_equipment::ExpectedMeanPower::ScheduleColumn { .. })
                ),
                "the control {load} load must resolve to a schedule column, not a profile fallback"
            );
        }
        control.step().expect("the control dwelling steps");

        let mut settings = DwellingSettings::new(test_sim_config(), None, 7, None);
        apply_sample(&sample, &mut settings).expect("the multiplier sample applies");
        let mut scaled =
            Dwelling::from_config(config_for(settings)).expect("the scaled dwelling builds");
        scaled.step().expect("the scaled dwelling steps");

        for load in ["MELs", "TV"] {
            let control_w = electric_w(&control, load);
            assert!(
                control_w > 0.0,
                "the control {load} load must draw power for the scaled comparison to mean \
                 anything; got {control_w} W"
            );
            let scaled_w = electric_w(&scaled, load);
            assert!(
                (scaled_w - 2.0 * control_w).abs() <= 1e-9 * control_w,
                "the sampled multiplier 2.0 must scale the {load} stepped power by exactly \
                 that factor: {scaled_w} W against the control's {control_w} W"
            );
        }
    }
}
