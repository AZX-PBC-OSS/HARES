//! The machine-readable input schema: `input_schema()` assembles, from
//! the typed definitions, the schema of every input the engine reads —
//! the config keys, the dwelling keys, the override targets, the schedule
//! columns, the defaults files and the HPXML elements.

use hares_input::input_schema::{self, InputSchema, OverrideClassSchema};
use hares_types::DescribeFields;

use crate::dwelling::{DwellingConfig, DwellingSettings};

/// The machine-readable schema of every input the engine reads. Every
/// section derives from the definitions beside the engine's own surfaces
/// (the serde deserialisations, the equipment registry, the schedule
/// column table, the defaults loader's read list, the HPXML element
/// lists), so a consumer that classifies its fields reads the schema
/// instead of HARES source.
///
/// The defaults files section is the read list of the shipped defaults
/// tree (the repository's `python/hares/defaults`, the packaged copy the
/// Python surface resolves): a missing tree fails the schema instead of
/// leaving the section silently empty.
#[must_use]
pub fn input_schema() -> InputSchema {
    let defaults_files =
        hares_input::input_schema::defaults_file_schemas(&crate::dwelling::shipped_defaults_dir())
            .expect("the shipped defaults tree reads");
    assemble(defaults_files)
}

fn assemble(defaults_files: Vec<String>) -> InputSchema {
    let registry = hares_equipment::EquipmentRegistry::new();
    let mut override_classes: Vec<OverrideClassSchema> = registry
        .known_names()
        .into_iter()
        .map(|class| {
            let fields = hares_equipment::sample_config::override_fields_for_class(class)
                .unwrap_or_else(|| {
                    panic!("the registry class '{class}' has no override field list")
                });
            OverrideClassSchema {
                name: class.to_string(),
                description: format!("the '{class}' equipment's config fields"),
                fields,
            }
        })
        .collect();
    // The reserved `envelope` override: not an equipment class, but an override
    // target the schema publishes the same way, from the scales' own
    // `DescribeFields` impl beside the definition (the input-schema row's owed
    // fold addition). The assembly's override-key validation exempts the key and
    // the scales' own deserialisation and bounds validation enforce it.
    override_classes.push(OverrideClassSchema {
        name: hares_input::ENVELOPE_OVERRIDE_KEY.to_string(),
        description: "the reserved 'envelope' override: the calibration scales the resolved \
             envelope layers multiply by, applied after the LUT row selection, the Kiva \
             soil volumetric heat capacity mode (physical HPXML k / alpha or the pinned \
             OpenStudio-HPXML BaseMaterial.Soil values written into ResStock/EnergyPlus \
             Foundation:Kiva:Settings inputs), and the optional numeric soil capacity \
             override"
            .to_string(),
        fields: <hares_input::EnvelopeScales as DescribeFields>::fields(),
    });
    // The reserved `natural_ventilation` override: the operable-window control
    // policy, published the same way from the config's own `DescribeFields`
    // impl beside the definition. The assembly's override-key validation
    // exempts the key and the config's own deserialisation and resolution
    // enforce it.
    override_classes.push(OverrideClassSchema {
        name: hares_input::NATURAL_VENTILATION_OVERRIDE_KEY.to_string(),
        description: "the reserved 'natural_ventilation' override: the operable-window \
             control mode, schedule, cutoffs and HVAC interlock the AFN solver evaluates"
            .to_string(),
        fields: <hares_input::NaturalVentilationControlConfig as DescribeFields>::fields(),
    });

    InputSchema {
        config_fields: <hares_input::SimulationConfig as DescribeFields>::fields(),
        dwelling_fields: <DwellingConfig as DescribeFields>::fields(),
        settings_fields: <DwellingSettings as DescribeFields>::fields(),
        override_classes,
        removed_keys: input_schema::removed_key_schemas(),
        schedule_columns: input_schema::schedule_column_schemas().0,
        unused_schedule_columns: input_schema::schedule_column_schemas().1,
        defaults_files,
        hpxml_elements: input_schema::hpxml_element_schemas(),
        rejected_hpxml_elements: input_schema::rejected_hpxml_element_schemas(),
    }
}

/// A sample spec of one override class: the class's sample config, so a
/// test's override lands on the same merge the assembly runs. A raw
/// class's sample keeps its config in the parameter bag (the raw
/// channel's own shape); `None` for a name no registry builds.
#[must_use]
pub fn sample_spec(class: &str) -> Option<hares_input::EquipmentSpec> {
    let config = hares_equipment::sample_config::sample_config_for_class(class)?;
    let mut parameters = serde_json::Map::new();
    let mut typed_config = None;
    match &config.payload {
        hares_equipment::ConfigPayload::Typed { .. } => typed_config = Some(config),
        hares_equipment::ConfigPayload::Raw { data } => {
            for (key, value) in data {
                parameters.insert(key.clone(), serde_json::to_value(value).unwrap_or_default());
            }
        }
    }
    Some(hares_input::EquipmentSpec {
        distribution_system_idref: None,
        name: class.to_string(),
        instance_name: None,
        fuel_type: hares_types::FuelType::Electric,
        parameters,
        typed_overrides: serde_json::Map::new(),
        zip_params: None,
        typed_config,
        system_id: None,
        related_hvac_idref: None,
        primary_role: None,
        heating_setpoint_source: None,
        cooling_setpoint_source: None,
        electrical_bus_id: None,
        hvac_sequence_rank: None,
        hvac_cooling_sequence_rank: None,
        hvac_is_backup: false,
        zone_key: None,
        head_zone_keys: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::{input_schema, sample_spec};
    use hares_input::input_schema::InputSchema;

    fn schema() -> InputSchema {
        input_schema()
    }

    /// A fully populated `SimulationConfig` serialised to TOML has exactly
    /// the schema's field names as keys; any other key is rejected.
    #[test]
    fn input_schema_config_fields_equal_accepted_keys() {
        let config = hares_input::SimulationConfig {
            metrics_min_hvac_runtime_fraction:
                hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION,
            metrics_min_hvac_delivered_j: hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J,
            daylight_saving: hares_input::DaylightSavingMode::default(),
            grid: Default::default(),
            max_memory_rows: Some(2_880_000),
            scenario_seed: Some(9),
            schedule_diversity: Default::default(),
            start_time: chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
                .expect("valid start time"),
            duration: chrono::Duration::hours(48),
            time_res: chrono::Duration::seconds(900),
            reports: vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(2),
                frequency: hares_input::Frequency::Timestep,
                destination: hares_input::Destination::Memory,
            }],
            diagnostics: false,
            metrics: false,
            output_chunk_size: 10_000,
            setpoint_deadband_c: Some(1.0),
            master_seed: 7,
            civil_timezone: Some("America/Denver".to_string()),
            site_location: hares_input::SiteLocationOverride {
                latitude_deg: Some(39.7),
                longitude_deg: Some(-104.9),
                elevation_m: Some(1609.0),
                utc_offset_h: Some(-7.0),
            },
            max_consecutive_step_failures: hares_input::DEFAULT_MAX_CONSECUTIVE_STEP_FAILURES,
            health_policy: hares_input::HealthPolicy::default(),
            first_hour_interpolation: hares_input::FirstHour::default(),
            weather_year: hares_input::WeatherYear::default(),
            warmup: hares_input::Warmup::default(),
            strict_envelope_lut: false,
            physics_profile: hares_input::PhysicsProfile::default(),
        };
        let toml = toml::to_string(&config).expect("the config serialises to TOML");
        let table: toml::Table = toml.parse().expect("the TOML parses");
        let schema_names: Vec<String> = schema()
            .config_fields
            .iter()
            .map(|field| field.name.clone())
            .collect();
        assert!(!schema_names.is_empty());
        for key in table.keys() {
            assert!(
                schema_names.contains(&key.to_string()),
                "the config accepts '{key}' but the schema does not list it"
            );
        }
        for name in &schema_names {
            assert!(
                table.contains_key(name),
                "the schema lists '{name}' but a fully populated config does not carry it"
            );
        }
        // Any other key is rejected by the config's own strict
        // deserialisation.
        let stray = "not_a_config_key = 1\nduration = 3600\ntime_res = 900\
                     \nstart_time = \"2023-01-01T00:00:00-07:00\"";
        assert!(
            toml::from_str::<hares_input::SimulationConfig>(stray).is_err(),
            "a key the schema does not list is rejected"
        );
    }

    /// The HVAC COP guards publish the same defaults, units and inclusive
    /// bounds that TOML parsing and validation enforce.
    #[test]
    fn hvac_cop_guard_fields_publish_their_validation_contract() {
        let schema = schema();
        let field = |name: &str| {
            schema
                .config_fields
                .iter()
                .find(|field| field.name == name)
                .unwrap_or_else(|| panic!("the schema publishes {name}"))
        };

        let runtime = field("metrics_min_hvac_runtime_fraction");
        assert_eq!(runtime.value_type, hares_types::ValueType::Number);
        assert_eq!(
            runtime.default,
            serde_json::json!(hares_input::DEFAULT_METRICS_MIN_HVAC_RUNTIME_FRACTION)
        );
        assert_eq!(runtime.unit, None, "a runtime fraction is unitless");
        assert_eq!(
            runtime.bounds,
            Some(hares_types::Bounds {
                min: Some(0.0),
                max: Some(1.0),
                ..Default::default()
            })
        );

        let delivered = field("metrics_min_hvac_delivered_j");
        assert_eq!(delivered.value_type, hares_types::ValueType::Number);
        assert_eq!(
            delivered.default,
            serde_json::json!(hares_input::DEFAULT_METRICS_MIN_HVAC_DELIVERED_J)
        );
        assert_eq!(delivered.unit.as_deref(), Some("J"));
        assert_eq!(
            delivered.bounds,
            Some(hares_types::Bounds {
                min: Some(0.0),
                max: None,
                ..Default::default()
            })
        );
    }

    /// For every class and field in the schema, an in-bounds override is
    /// accepted by assembly, and a field name not in the schema is
    /// rejected naming the class and the field. The test iterates the
    /// schema and holds no list of its own.
    #[test]
    fn input_schema_overrides_match_enforcement() {
        let schema = schema();
        assert!(!schema.override_classes.is_empty());
        for class in &schema.override_classes {
            assert!(
                !class.fields.is_empty(),
                "class '{}' lists its fields",
                class.name
            );
            if class.name == hares_input::ENVELOPE_OVERRIDE_KEY
                || class.name == hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
            {
                // The reserved `envelope` and `natural_ventilation` overrides
                // have no equipment sample and no merged equipment config:
                // their enforcement is their own deserialisation and
                // validation, pinned here for envelope scales and by the
                // natural-ventilation config's own schema tests.
                continue;
            }
            let spec = sample_spec(&class.name)
                .unwrap_or_else(|| panic!("class '{}': the registry builds a sample", class.name));
            let sample_data = spec
                .typed_config
                .as_ref()
                .and_then(|typed| match &typed.payload {
                    hares_equipment::ConfigPayload::Typed { data, .. } => Some(data.clone()),
                    hares_equipment::ConfigPayload::Raw { data } => serde_json::to_value(data).ok(),
                })
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
            let current = sample_data.clone();
            // Every field of the class: the sample's own value when it
            // carries one, else the first shape the merge accepts against
            // the sample's base (an `Option`'s null among them). The
            // found override map lands in one merge, accepted.
            // The override carries exactly the schema's fields: the
            // sample's own value when it carries one, else the first
            // shape the merge accepts against the sample's base (an
            // `Option`'s null among them). The found override map lands
            // in one merge, accepted.
            let mut overrides = serde_json::Map::new();
            for field in &class.fields {
                if let Some(own) = current.get(&field.name) {
                    overrides.insert(field.name.clone(), own.clone());
                    continue;
                }
                let candidates = [
                    serde_json::json!(1.0),
                    serde_json::json!("s"),
                    serde_json::json!(true),
                    serde_json::json!([1.0]),
                    serde_json::json!({}),
                    serde_json::Value::Null,
                ];
                let found = candidates
                    .into_iter()
                    .find(|value| {
                        let mut trial = sample_data.clone();
                        if let serde_json::Value::Object(trial_map) = &mut trial {
                            // The reserved keys the assembly assigns (the
                            // equipment id) are not the override's, so
                            // the trial carries only the schema's fields,
                            // the ones already resolved beside the
                            // candidate (a count parameter the family's
                            // keys read, `phase_len` for `phase_0_*`).
                            trial_map.remove("equipment_id");
                            for (resolved, value) in &overrides {
                                trial_map.insert(resolved.clone(), value.clone());
                            }
                            trial_map.insert(field.name.clone(), value.clone());
                        }
                        crate::dwelling::conversions::merged_equipment_config(
                            &spec,
                            &serde_json::json!({ class.name.clone(): trial }),
                        )
                        .is_ok()
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "class '{}': the field '{}' accepts no probe \
                             value against the sample",
                            class.name, field.name
                        )
                    });
                overrides.insert(field.name.clone(), found);
            }
            crate::dwelling::conversions::merged_equipment_config(
                &spec,
                &serde_json::json!({ class.name.clone(): overrides }),
            )
            .unwrap_or_else(|err| {
                panic!(
                    "class '{}': an in-bounds override of every listed field is accepted: {err}",
                    class.name
                )
            });
            // A field name not in the schema is rejected naming the class
            // and the field.
            let bogus =
                serde_json::json!({ class.name.clone(): {"not_a_field_of_this_class": 1.0} });
            let err = crate::dwelling::conversions::merged_equipment_config(&spec, &bogus)
                .expect_err("an unknown field is rejected");
            let message = err.to_string();
            assert!(
                message.contains(&class.name) && message.contains("not_a_field_of_this_class"),
                "the rejection names the class and the field: {message}"
            );
        }
    }

    /// A valid non-empty nested `curves` override is accepted by the merge
    /// on every DX config, while an empty curves object and an unknown
    /// nested key are rejected. The merge is the composition path a TOML or
    /// JSON override takes, so this pins the nested-object schema the four
    /// DX configs publish.
    #[test]
    fn nested_curves_overrides_are_accepted_and_invalid_ones_rejected() {
        use serde_json::json;
        let valid_curves = json!({
            "stages": [{
                "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }]
        });
        for class in ["Air Conditioner", "Room AC", "ASHP Heater", "ASHP Cooler"] {
            let spec =
                sample_spec(class).unwrap_or_else(|| panic!("class '{class}' builds a sample"));

            let accepted = json!({ class: {"curves": valid_curves.clone()} });
            let merged = crate::dwelling::conversions::merged_equipment_config(&spec, &accepted)
                .unwrap_or_else(|err| {
                    panic!("class '{class}': a valid nested curves override is accepted: {err}")
                });
            let hares_equipment::ConfigPayload::Typed { data, .. } = &merged.payload else {
                panic!("class '{class}': the merged config stays typed");
            };
            assert_eq!(
                data.get("curves"),
                Some(&valid_curves),
                "class '{class}': the accepted override reaches the merged typed config"
            );

            let empty = json!({ class: {"curves": {}} });
            let err = crate::dwelling::conversions::merged_equipment_config(&spec, &empty)
                .expect_err("an empty curves object is rejected");
            let message = err.to_string();
            assert!(
                message.contains("curves") || message.contains("stages"),
                "class '{class}': the empty-curves rejection names the field: {message}"
            );

            let unknown = json!({ class: {"curves": {
                "stages": [{
                    "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
                }],
                "not_a_curve_key": 1
            }}});
            let err = crate::dwelling::conversions::merged_equipment_config(&spec, &unknown)
                .expect_err("an unknown nested key is rejected");
            assert!(
                err.to_string().contains("not_a_curve_key"),
                "class '{class}': the unknown-key rejection names the key: {err}"
            );
        }

        // A TOML override reaches the merge as the same JSON value: the
        // TOML spelling of the accepted override is accepted too.
        let toml_override: toml::Value = toml::from_str(
            "[\"Air Conditioner\".curves]\nstages = [{ capacity_ft = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0], eir_ft = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0] }]\n",
        )
        .expect("the TOML override parses");
        let as_json = serde_json::to_value(toml_override).expect("TOML converts to JSON");
        let spec = sample_spec("Air Conditioner").expect("the class builds a sample");
        let merged = crate::dwelling::conversions::merged_equipment_config(&spec, &as_json)
            .expect("the TOML nested curves override is accepted");
        let hares_equipment::ConfigPayload::Typed { data, .. } = &merged.payload else {
            panic!("the TOML-merged config stays typed");
        };
        assert_eq!(
            data.get("curves"),
            as_json
                .get("Air Conditioner")
                .and_then(|config| config.get("curves")),
            "the TOML override reaches the merged typed config"
        );
    }

    /// A valid non-empty nested `secondary_pf` override is accepted by the
    /// merge on every applicable config, while an unknown nested key is
    /// rejected. The merge is the composition path a TOML or JSON override
    /// takes, so this pins the nested-object schema the applicable configs
    /// publish.
    #[test]
    fn nested_secondary_pf_overrides_are_accepted_and_invalid_ones_rejected() {
        use serde_json::json;
        for (class, valid) in [
            ("Air Conditioner", json!({"fan": 0.9})),
            ("Room AC", json!({"fan": 0.9})),
            ("ASHP Heater", json!({"fan": 0.9})),
            ("ASHP Cooler", json!({"fan": 0.9})),
            ("MSHP Heater", json!({"fan": 0.9})),
            ("MSHP Cooler", json!({"fan": 0.9})),
            ("Electric Furnace", json!({"fan": 0.9})),
            ("Electric Boiler", json!({"pump": 0.9})),
        ] {
            let spec =
                sample_spec(class).unwrap_or_else(|| panic!("class '{class}' builds a sample"));

            let accepted = json!({ class: {"secondary_pf": valid.clone()} });
            let merged = crate::dwelling::conversions::merged_equipment_config(&spec, &accepted)
                .unwrap_or_else(|err| {
                    panic!("class '{class}': a valid secondary_pf override is accepted: {err}")
                });
            let hares_equipment::ConfigPayload::Typed { data, .. } = &merged.payload else {
                panic!("class '{class}': the merged config stays typed");
            };
            assert_eq!(
                data.get("secondary_pf"),
                Some(&valid),
                "class '{class}': the accepted override reaches the merged typed config"
            );

            let unknown = json!({ class: {"secondary_pf": {"not_a_component": 0.9}} });
            let err = crate::dwelling::conversions::merged_equipment_config(&spec, &unknown)
                .expect_err("an unknown nested key is rejected");
            assert!(
                err.to_string().contains("not_a_component"),
                "class '{class}': the unknown-key rejection names the key: {err}"
            );
        }
    }

    /// The schema's override classes are the equipment registry's names
    /// plus the reserved `envelope` and `natural_ventilation` keys.
    #[test]
    fn input_schema_classes_equal_registry() {
        let registry = hares_equipment::EquipmentRegistry::new();
        let mut expected: Vec<String> = registry
            .known_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        expected.push(hares_input::ENVELOPE_OVERRIDE_KEY.to_string());
        expected.push(hares_input::NATURAL_VENTILATION_OVERRIDE_KEY.to_string());
        expected.sort_unstable();
        let mut actual: Vec<String> = schema()
            .override_classes
            .iter()
            .map(|class| class.name.clone())
            .collect();
        actual.sort();
        assert_eq!(actual, expected);
    }

    /// The reserved `envelope` class lists the two scales with default 1.0
    /// and bounds (0, 10], the soil capacity mode with its default token, and
    /// the optional positive soil volumetric heat capacity override, and the
    /// enforcement still rejects an unknown field naming it (the schema's own
    /// envelope-scales acceptance).
    #[test]
    fn envelope_scales_described_with_bounds() {
        use hares_types::ValueType;
        let schema = schema();
        let class = schema
            .override_classes
            .iter()
            .find(|class| class.name == hares_input::ENVELOPE_OVERRIDE_KEY)
            .expect("the reserved 'envelope' override is published");
        let mut names: Vec<&str> = class.fields.iter().map(|f| f.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "opaque_r_scale",
                "soil_capacity_mode",
                "soil_volumetric_heat_capacity_j_m3_k",
                "thermal_mass_scale"
            ]
        );
        let mode = class
            .fields
            .iter()
            .find(|field| field.name == "soil_capacity_mode")
            .expect("the soil capacity mode field is published");
        assert_eq!(mode.value_type, ValueType::String);
        assert_eq!(mode.default, serde_json::json!("physical_hpxml"));
        assert!(mode.bounds.is_none(), "the mode enum carries no bounds");
        let description = mode
            .description
            .as_deref()
            .expect("the mode field describes its tokens");
        assert!(
            description.contains("physical_hpxml") && description.contains("energyplus_parity"),
            "the description names both mode tokens: {description}"
        );
        for name in ["opaque_r_scale", "thermal_mass_scale"] {
            let field = class
                .fields
                .iter()
                .find(|field| field.name == name)
                .expect("the scale field is published");
            assert_eq!(
                field.value_type,
                ValueType::Number,
                "{name}: a scale is a float"
            );
            assert_eq!(field.default, serde_json::json!(1.0), "the unit default");
            let bounds = field.bounds.expect("the bounds are published");
            assert_eq!(bounds.min, Some(0.0));
            assert!(bounds.min_exclusive, "zero is excluded");
            assert_eq!(bounds.max, Some(10.0));
            assert!(!bounds.max_exclusive, "ten is included");
        }
        let soil = class
            .fields
            .iter()
            .find(|field| field.name == "soil_volumetric_heat_capacity_j_m3_k")
            .expect("the soil override field is published");
        assert_eq!(soil.value_type, ValueType::Number);
        assert!(soil.default.is_null(), "absent by default");
        let bounds = soil.bounds.expect("the soil bounds are published");
        assert_eq!(bounds.min, Some(0.0));
        assert!(bounds.min_exclusive, "zero is excluded");
        assert_eq!(bounds.max, None);
        let err = hares_input::EnvelopeScales::validate(
            &serde_json::from_value::<hares_input::EnvelopeScales>(serde_json::json!({
                "opaque_r_scale": 0.0,
            }))
            .expect("the field is a known one"),
        )
        .expect_err("an out-of-bounds scale is rejected");
        assert!(
            err.to_string().contains("opaque_r_scale") && err.to_string().contains("(0, 10]"),
            "the rejection names the field and the bounds: {err}"
        );
    }

    /// A valid nested `branch_circuit` override is accepted by the merge on
    /// the resistance water heater, while an unknown nested key and a missing
    /// breaker rating are rejected. The merge is the composition path a TOML
    /// or JSON override takes, so this pins the nested-object schema the
    /// config publishes.
    #[test]
    fn nested_branch_circuit_overrides_are_accepted_and_invalid_ones_rejected() {
        use serde_json::json;
        let class = "Electric Resistance Water Heater";
        let spec = sample_spec(class).unwrap_or_else(|| panic!("class '{class}' builds a sample"));

        let accepted = json!({ class: {"branch_circuit": {
            "voltage_v": 240.0,
            "breaker_a": 30,
            "phase_count": 1,
            "continuous_derate": 0.8,
        }}});
        let merged = crate::dwelling::conversions::merged_equipment_config(&spec, &accepted)
            .unwrap_or_else(|err| {
                panic!("class '{class}': a valid nested branch_circuit override is accepted: {err}")
            });
        let hares_equipment::ConfigPayload::Typed { data, .. } = &merged.payload else {
            panic!("class '{class}': the merged config stays typed");
        };
        assert_eq!(
            data.get("branch_circuit"),
            accepted.get(class).and_then(|c| c.get("branch_circuit")),
            "the accepted override reaches the merged typed config"
        );

        let unknown = json!({ class: {"branch_circuit": {"breaker_a": 30, "volts": 240.0}} });
        let err = crate::dwelling::conversions::merged_equipment_config(&spec, &unknown)
            .expect_err("an unknown nested key is rejected");
        assert!(
            err.to_string().contains("volts"),
            "the unknown-key rejection names the key: {err}"
        );

        let missing_breaker = json!({ class: {"branch_circuit": {"voltage_v": 240.0}} });
        let err = crate::dwelling::conversions::merged_equipment_config(&spec, &missing_breaker)
            .expect_err("a missing breaker rating is rejected");
        assert!(
            err.to_string().contains("breaker_a"),
            "the rejection names the missing key: {err}"
        );
    }

    /// A class publishes a load-fraction override field as a unitless number
    /// with inclusive `[0.0, 1.0]` bounds, matching the fail-closed runtime check.
    fn assert_publishes_unitless_fraction_bounds(
        schema: &InputSchema,
        class_name: &str,
        field_name: &str,
    ) {
        let class = schema
            .override_classes
            .iter()
            .find(|class| class.name == class_name)
            .unwrap_or_else(|| panic!("class '{class_name}' is published"));
        let field = class
            .fields
            .iter()
            .find(|field| field.name == field_name)
            .unwrap_or_else(|| panic!("class '{class_name}' publishes {field_name}"));
        assert_eq!(
            field.value_type,
            hares_types::ValueType::Number,
            "class '{class_name}' publishes a numeric {field_name}"
        );
        assert_eq!(
            field.unit, None,
            "class '{class_name}' publishes a unitless {field_name}"
        );
        let bounds = field
            .bounds
            .unwrap_or_else(|| panic!("class '{class_name}' publishes bounds on {field_name}"));
        assert_eq!(bounds.min, Some(0.0), "class '{class_name}' {field_name}");
        assert_eq!(bounds.max, Some(1.0), "class '{class_name}' {field_name}");
        assert!(!bounds.min_exclusive, "class '{class_name}' {field_name}");
        assert!(!bounds.max_exclusive, "class '{class_name}' {field_name}");
    }

    /// The symmetric heating classes publish the load-fraction override with
    /// inclusive `[0.0, 1.0]` bounds, matching the fail-closed runtime check.
    #[test]
    fn heating_load_fraction_overrides_publish_inclusive_bounds() {
        let schema = schema();
        for class_name in [
            "Gas Furnace",
            "Electric Furnace",
            "Gas Boiler",
            "Electric Boiler",
            "Electric Baseboard",
        ] {
            assert_publishes_unitless_fraction_bounds(&schema, class_name, "fraction_load_served");
        }
    }

    /// The cooling classes publish the load-fraction override with inclusive
    /// `[0.0, 1.0]` bounds, so the central AC and the room AC agree on the
    /// shape their override accepts.
    #[test]
    fn cooling_load_fraction_overrides_publish_inclusive_bounds() {
        let schema = schema();
        for class_name in ["Air Conditioner", "Room AC"] {
            assert_publishes_unitless_fraction_bounds(&schema, class_name, "fraction_load_served");
        }
    }

    /// Heat pump and ideal HVAC classes publish inclusive `[0.0, 1.0]` bounds
    /// on both heating and cooling load-fraction overrides, matching the
    /// fail-closed runtime check.
    #[test]
    fn dual_axis_hvac_load_fraction_overrides_publish_inclusive_bounds() {
        let schema = schema();
        for class_name in [
            "Ideal HVAC",
            "ASHP Heater",
            "ASHP Cooler",
            "MSHP Heater",
            "MSHP Cooler",
            "GSHP Heater",
            "GSHP Cooler",
            "WSHP Heater",
            "WSHP Cooler",
        ] {
            assert_publishes_unitless_fraction_bounds(
                &schema,
                class_name,
                "fraction_heating_load_served",
            );
            assert_publishes_unitless_fraction_bounds(
                &schema,
                class_name,
                "fraction_cooling_load_served",
            );
        }
    }

    /// The unit tokens a field name's suffix forbids in its description:
    /// the suffix names the field's unit (the SI rename made the names
    /// true), so a description claiming another scaled or
    /// wrong-dimension unit contradicts the field. Tokens are compared
    /// case-insensitively after splitting the description on
    /// non-alphanumeric characters, so "kWh/mi" yields the `kwh` token
    /// and "kilowatt-hour" the `kilowatt` one.
    fn forbidden_unit_tokens(name: &str) -> &'static [&'static str] {
        if name.ends_with("_w") {
            &["kw", "kwh", "kva", "kilowatt", "kilowatts"]
        } else if name.ends_with("_j") {
            &["kw", "kwh", "kilowatt", "kilowatts"]
        } else if name.ends_with("_va") {
            &["kw", "kwh", "kva", "kilowatt", "kilowatts"]
        } else if name.ends_with("_kwh") {
            &["kw", "kva", "joule", "joules"]
        } else {
            &[]
        }
    }

    /// The published descriptions state the field's own unit: a field
    /// whose name ends `_w` never claims kW in its description, and the
    /// `_j`, `_va` and `_kwh` names likewise. The walk covers every
    /// published section, the override classes included.
    #[test]
    fn published_descriptions_state_the_fields_own_unit() {
        let schema = schema();
        let mut failures = Vec::new();
        let mut walk = |section: &str, fields: &[hares_types::FieldSchema]| {
            for field in fields {
                let Some(description) = &field.description else {
                    continue;
                };
                let forbidden = forbidden_unit_tokens(&field.name);
                if forbidden.is_empty() {
                    continue;
                }
                let claimed: Vec<&str> = description
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .filter(|token| forbidden.contains(&token.to_ascii_lowercase().as_str()))
                    .collect();
                if !claimed.is_empty() {
                    failures.push(format!(
                        "{section}.{}: the description names {:?} but the field's unit is its \
                         suffix: {description:?}",
                        field.name, claimed
                    ));
                }
            }
        };
        walk("config_fields", &schema.config_fields);
        walk("dwelling_fields", &schema.dwelling_fields);
        walk("settings_fields", &schema.settings_fields);
        for class in &schema.override_classes {
            walk(&format!("override_classes.{}", class.name), &class.fields);
        }
        assert!(
            failures.is_empty(),
            "a published description must not contradict its field's unit:\n{}",
            failures.join("\n")
        );
    }

    /// Two calls serialise to the same JSON bytes.
    #[test]
    fn input_schema_json_is_deterministic() {
        let first = serde_json::to_string(&schema()).expect("the schema serialises");
        let second = serde_json::to_string(&schema()).expect("the schema serialises");
        assert_eq!(first, second);
    }

    /// The schema's JSON round-trips.
    #[test]
    fn input_schema_json_round_trips() {
        let schema = schema();
        let json = serde_json::to_string(&schema).expect("serialises");
        let round: InputSchema = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(round, schema);
    }

    /// The schedule columns' schemas are the column table's reads and the
    /// NotUsed entries (the hares-input half's own pins carry the table
    /// equality; this one pins the assembly carries them).
    #[test]
    fn input_schema_carries_the_schedule_columns() {
        let schema = schema();
        assert!(!schema.schedule_columns.is_empty());
        assert!(!schema.unused_schedule_columns.is_empty());
        assert!(
            schema
                .schedule_columns
                .iter()
                .any(|column| column.name == "occupants")
        );
    }

    /// Both EV registry spellings publish the config-backed `driver_mode`
    /// field, so a consumer classifying inputs reads it from the schema
    /// rather than from HARES source.
    #[test]
    fn input_schema_publishes_ev_driver_mode_for_both_spellings() {
        let schema = schema();
        for class_name in ["EV", "Electric Vehicle"] {
            let class = schema
                .override_classes
                .iter()
                .find(|class| class.name == class_name)
                .unwrap_or_else(|| panic!("the schema publishes the class '{class_name}'"));
            assert!(
                class.fields.iter().any(|field| field.name == "driver_mode"),
                "the class '{class_name}' publishes the driver_mode field"
            );
        }
    }

    /// A Manual override reaches the typed config through the same merge
    /// assembly uses, under either EV registry spelling. Publishing the field
    /// alone would not protect this wiring from dropping the override.
    #[test]
    fn ev_driver_mode_override_reaches_typed_config_for_both_spellings() {
        for class_name in ["EV", "Electric Vehicle"] {
            let spec = sample_spec(class_name)
                .unwrap_or_else(|| panic!("the registry builds a '{class_name}' sample"));
            let merged = crate::dwelling::conversions::merged_equipment_config(
                &spec,
                &serde_json::json!({class_name: {"driver_mode": "Manual"}}),
            )
            .unwrap_or_else(|err| panic!("'{class_name}' accepts driver_mode: {err}"));
            let config = merged
                .require_typed::<hares_equipment::EvConfig>("EV")
                .expect("the merged EV config deserializes");
            assert_eq!(
                config.driver_mode,
                Some(hares_types::EvDriverMode::Manual),
                "the Manual override must reach the '{class_name}' typed config"
            );
        }
    }

    /// The HPXML elements' schemas are the declared lists.
    #[test]
    fn input_schema_carries_the_hpxml_elements() {
        let schema = schema();
        assert!(!schema.hpxml_elements.is_empty());
        assert!(!schema.rejected_hpxml_elements.is_empty());
        // The choice children the parser reads and errors on: the
        // type-element dispatches' vocabulary is declared beside every
        // other element and published the same way.
        for name in [
            "AboveApartment",
            "Ambient",
            "Basement",
            "BelowApartment",
            "CathedralCeiling",
            "Crawlspace",
            "FlatRoof",
            "SlabOnGrade",
        ] {
            assert!(
                schema
                    .hpxml_elements
                    .iter()
                    .any(|element| element.name == name),
                "the schema's HPXML elements list the choice child {name}"
            );
        }
        let attached = schema
            .hpxml_elements
            .iter()
            .find(|element| element.name == "AttachedToZone")
            .expect("the schema publishes AttachedToZone");
        for context in [
            "BuildingDetails/Systems/HVAC/*/AttachedToZone",
            "BuildingDetails/Systems/HVAC/HVACControl/AttachedToZone",
            "BuildingDetails/Appliances/*/AttachedToZone",
            "BuildingDetails/Systems/MechanicalVentilation/VentilationFans/VentilationFan/AttachedToZone",
        ] {
            assert!(
                attached.context.contains(context),
                "AttachedToZone declares every parser context including {context}: {}",
                attached.context
            );
        }
        let description = attached.description.to_ascii_lowercase();
        assert!(
            description.contains("appliance") && description.contains("ventilation fan"),
            "AttachedToZone's description names appliances and ventilation fans: {}",
            attached.description
        );
    }
}
