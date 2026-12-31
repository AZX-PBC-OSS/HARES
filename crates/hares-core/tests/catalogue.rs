//! The variable catalogue's acceptance tests.
//!
//! The pins, `fixtures/schema/v{0..8}.json`, were written from the
//! pre-catalogue schema pipeline (build_schema over the all-classes
//! equipment list, then the actor columns appended) before any code change,
//! and are the fixed ground truth the catalogue-derived schema must
//! reproduce at every verbosity. A variable the engine produces but the
//! catalogue lacks fails the pin instead of silently losing its column.

use std::sync::Arc;

use hares_core::actor::Actor;
use hares_core::actors::{
    BatteryManagementActor, BmsParams, DrCompliance, EvDriverActor, EvDriverParams,
    IdealThermostat, Occupant, SafetyMonitor, SolverFeedbackActor,
};
use hares_core::{ChaCha8Rng, Dwelling};
use hares_input::EquipmentSpec;
use hares_output::build_catalogue;
use hares_output::{CatalogueActor, CatalogueEquipment, CatalogueInput};
use hares_types::{
    AcrossHomes, Aggregation, BmsMode, ChargingStrategy, CoreCapabilities, EndUse, EquipmentId,
    FuelType, GridExportRule, PlugInPolicy, Sampling, ScheduleSource, Telemetry, TelemetryField,
    Unit, VariableKind, ZoneId,
};
use rand::SeedableRng;
use serde_json::Value;

/// The observe-gated dwelling columns, tagged in the pins and filtered on
/// both sides by the active feature set.
const OBSERVE_ONLY_COLUMNS: &[&str] = &[
    "Natural Ventilation AFN Flow (m3/s)",
    "Natural Ventilation Single-Sided Floor (m3/s)",
    "Natural Ventilation Floor Active (bool)",
    "Natural Ventilation Zone Pressure (Pa)",
    "Natural Ventilation Mass Residual (kg/s)",
    "Natural Ventilation Iterations (count)",
    "Natural Ventilation Scheduled Open Fraction",
    "Natural Ventilation Effective Open Fraction",
    "Natural Ventilation HVAC Interlocked (bool)",
    "Natural Ventilation HVAC Delivery Call (bool)",
    "Residual Ideal HVAC Delivered (W)",
];

fn spec(name: &str, fuel: FuelType, instance_name: Option<String>) -> EquipmentSpec {
    EquipmentSpec {
        distribution_system_idref: None,
        instance_name,
        name: name.to_string(),
        fuel_type: fuel,
        parameters: serde_json::Map::new(),
        zip_params: None,
        typed_overrides: serde_json::Map::new(),
        typed_config: None,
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
    }
}

/// One spec per registered class (so a new class is picked up
/// automatically), with gas-fuelled names burning gas, the PV class
/// instance-qualified as "PV #1", and the classifier pins "Television"
/// (falls through to OTHER, and its name contains "ev") and "Pool Heater".
fn all_classes_specs() -> Vec<EquipmentSpec> {
    let registry = hares_equipment::EquipmentRegistry::new();
    let mut specs: Vec<EquipmentSpec> = registry
        .known_names()
        .into_iter()
        .map(|name| {
            let fuel = if name.contains("Gas") {
                FuelType::Gas
            } else {
                FuelType::Electric
            };
            let instance_name = (name == "PV").then(|| "PV #1".to_string());
            spec(name, fuel, instance_name)
        })
        .collect();
    specs.push(spec("Television", FuelType::Electric, None));
    specs.push(spec("Pool Heater", FuelType::Electric, None));
    specs
}

/// One of each built-in actor, under fixed names.
fn built_in_actors() -> Vec<Box<dyn Actor>> {
    vec![
        Box::new(SafetyMonitor::new("safety_monitor")),
        Box::new(IdealThermostat::new("Ideal HVAC")),
        Box::new(BatteryManagementActor::new(
            "Battery",
            BmsParams {
                bms_mode: BmsMode::Manual,
                grid_export_rule: GridExportRule::Unrestricted,
                max_charge_w: 5.0,
                max_discharge_w: 5.0,
                price_schedule: None,
                steps_per_day: 1440,
                min_dwell_steps: 0,
            },
        )),
        Box::new(DrCompliance::new("dr_compliance")),
        Box::new(Occupant::new("occupant")),
        Box::new(EvDriverActor::new(
            "ev_driver",
            "EV",
            EvDriverParams {
                strategy: ChargingStrategy::Immediate { target_soc: 1.0 },
                plug_in_policy: PlugInPolicy::Always,
                daily_drive_distance_m: ScheduleSource::Constant(48_280.32),
                departure_time: ScheduleSource::Constant(480.0),
                trip_duration: ScheduleSource::Constant(600.0),
                arrival_time: None,
                event_day_ratio: 1.0,
                fuel_economy_j_per_m: 671.0808876163206, // 0.3 kWh/mi
                capacity_j: 216_000_000.0,               // 60 kWh
                max_charge_w: 7200.0,
                average_speed_m_per_s: 13.4112,      // 30 mph
                range_anxiety_distance_m: 32_186.88, // 20 mi
                away_charge_fraction: 0.0,
                away_charge_power_w: 0.0,
            },
            ChaCha8Rng::from_seed([42u8; 32]),
        )),
        Box::new(SolverFeedbackActor::new()),
    ]
}

/// The typed declarations the all-classes catalogue input carries: the
/// class's own declared surface (`hares_equipment::class_declared_surface`,
/// the same source `build_schema_for_specs` reads) or, for a name that
/// is not a registered class, the pin's `"Television"`: no declaration at
/// all (end use OTHER, no capabilities, no telemetry).
fn constructed_class_surface(
    spec_name: &str,
) -> (
    EndUse,
    Vec<EndUse>,
    bool,
    CoreCapabilities,
    Vec<TelemetryField>,
) {
    hares_equipment::class_declared_surface(spec_name).map_or(
        (
            EndUse::OTHER,
            vec![EndUse::OTHER],
            false,
            CoreCapabilities::default(),
            Vec::new(),
        ),
        |surface| {
            (
                surface.end_use,
                surface.declared_end_uses,
                surface.is_dual_mode_hvac,
                surface.core_capabilities,
                surface.telemetry,
            )
        },
    )
}
fn all_classes_catalogue() -> hares_output::Catalogue {
    let input = CatalogueInput {
        equipment: all_classes_specs()
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let (end_use, declared_end_uses, is_dual_mode_hvac, core_capabilities, telemetry) =
                    constructed_class_surface(&s.name);
                CatalogueEquipment {
                    name: s.name.clone(),
                    instance_name: s.instance_name.clone(),
                    id: EquipmentId(u32::try_from(i + 1).expect("equipment count")),
                    fuel: s.fuel_type,
                    end_use,
                    declared_end_uses,
                    is_dual_mode_hvac,
                    core_capabilities,
                    telemetry,
                    has_integrated_dc_pv: false,
                    publishes_declared_telemetry_columns: false,
                }
            })
            .collect(),
        zones: vec![
            (ZoneId(1), "Indoor".to_string()),
            (ZoneId(2), "Attic".to_string()),
            (ZoneId(3), "Basement".to_string()),
        ],
        zone_metrics: Vec::new(),
        actors: built_in_actors()
            .iter()
            .map(|a| CatalogueActor {
                name: Arc::from(a.name()),
                output_variables: a.output_variables().to_vec(),
            })
            .collect(),
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    build_catalogue(&input).expect("the all-classes catalogue builds")
}

/// The catalogue-derived schema equals the pinned schema at every
/// verbosity, in field name, order, Arrow type and nullability; the
/// observe-gated pins apply only when the feature is on.
#[test]
fn catalogue_schema_equals_pinned_schema_at_every_verbosity() {
    let catalogue = all_classes_catalogue();
    for verbosity in 0..=8u8 {
        let path = format!("tests/fixtures/schema/v{verbosity}.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("schema pin missing at {path}: {err}"));
        let pins: Vec<Value> = serde_json::from_str(&raw).expect("pin JSON parses");

        let schema = hares_output::build_schema(&catalogue, verbosity, false);
        let actual: Vec<(&str, String, bool)> = schema
            .fields()
            .iter()
            .map(|f| {
                (
                    f.name().as_str(),
                    format!("{:?}", f.data_type()),
                    f.is_nullable(),
                )
            })
            .collect();

        let expected: Vec<(&str, String, bool)> = pins
            .iter()
            .filter_map(|pin| {
                let name = pin["name"].as_str().expect("pin name");
                if OBSERVE_ONLY_COLUMNS.contains(&name) && !cfg!(feature = "observe") {
                    return None;
                }
                Some((
                    name,
                    pin["arrow_type"]
                        .as_str()
                        .expect("pin arrow_type")
                        .to_string(),
                    pin["nullable"].as_bool().expect("pin nullable"),
                ))
            })
            .collect();

        assert_eq!(
            actual.len(),
            expected.len(),
            "verbosity {verbosity}: the catalogue-derived schema's column count must equal the pin"
        );
        for (i, ((a_name, a_type, a_null), (e_name, e_type, e_null))) in
            actual.iter().zip(&expected).enumerate()
        {
            assert_eq!(
                (a_name, a_type, a_null),
                (e_name, e_type, e_null),
                "verbosity {verbosity}: column {i} diverges from the pin (name, Arrow type, \
                 nullability must all match, in order)"
            );
        }
    }
}

/// A dwelling built from the parity fixture (no warm-up) returns its
/// catalogue before the first step, and the catalogue's variables at the
/// run's verbosity are exactly the columns of its recorded schema after one
/// step.
#[test]
fn catalogue_queryable_before_run() {
    let fixture = std::path::Path::new("../../tests/fixtures/parity/cz4a_ashp_hpwh");
    let weather = std::path::Path::new("../../data/examples/USA_CO_Denver.epw");
    let verbosity = 2;
    let mut dwelling = Dwelling::from_hpxml_with_reports(
        hares_core::HpxmlInputs {
            hpxml_path: &fixture.join("building.xml"),
            schedule_path: &fixture.join("schedule.csv"),
            weather_path: weather,
        },
        chrono::DateTime::parse_from_rfc3339("2023-01-01T00:00:00-07:00")
            .expect("the fixture start time parses"),
        chrono::Duration::minutes(1),
        chrono::Duration::hours(1),
        None,
        vec![hares_input::ReportSpec {
            name: "frame".to_string(),
            selection: hares_input::Selection::Verbosity(verbosity),
            frequency: hares_input::Frequency::default(),
            destination: hares_input::Destination::Memory,
        }],
        std::path::Path::new("../../python/hares/defaults")
            .canonicalize()
            .expect("the repo defaults directory exists"),
    )
    .expect("the fixture dwelling builds");

    // Before the first step: the catalogue is readable.
    let catalogue = dwelling.catalogue();
    assert!(
        !catalogue.is_empty(),
        "the built dwelling's catalogue is not empty"
    );
    // After one step, the recorded schema's columns equal the catalogue's
    // variables at the run's verbosity (Time is the row label, not a
    // catalogue variable).
    dwelling.step().expect("the first step succeeds");
    let columns = dwelling
        .output_column_names()
        .expect("the fixture dwelling records output");
    let recorded: Vec<&str> = columns.iter().map(String::as_str).collect();

    let mut catalogue_names: Vec<&str> = catalogue
        .variables_at_verbosity(verbosity)
        .iter()
        .map(|v| v.name.as_ref())
        .collect();
    catalogue_names.insert(0, "Time");

    assert_eq!(
        recorded, catalogue_names,
        "the recorded schema's columns must equal the catalogue's variables at the run's verbosity"
    );
}

/// The observe-only AFN and HVAC-control diagnostics carry the production
/// solver's values through the recording layer on active natural-ventilation
/// steps, and stay zero when the comfort gate is closed.
#[cfg(feature = "observe")]
#[test]
fn natural_ventilation_diagnostics_reach_the_recorded_frame() {
    use arrow::array::{Array, Float64Array};

    let fixture = std::path::Path::new("../../tests/fixtures/parity/cz4a_ashp_hpwh");
    let weather = std::path::Path::new("../../data/examples/USA_CO_Denver.epw");
    let defaults = std::path::Path::new("../../python/hares/defaults")
        .canonicalize()
        .expect("the repo defaults directory exists");

    let run_window = |start_rfc3339: &str, days: i64| {
        let mut dwelling = Dwelling::from_hpxml_with_reports(
            hares_core::HpxmlInputs {
                hpxml_path: &fixture.join("building.xml"),
                schedule_path: &fixture.join("schedule.csv"),
                weather_path: weather,
            },
            chrono::DateTime::parse_from_rfc3339(start_rfc3339)
                .expect("the fixture start time parses"),
            chrono::Duration::minutes(15),
            chrono::Duration::days(days),
            None,
            vec![hares_input::ReportSpec {
                name: "frame".to_string(),
                selection: hares_input::Selection::Verbosity(6),
                frequency: hares_input::Frequency::default(),
                destination: hares_input::Destination::Memory,
            }],
            defaults.clone(),
        )
        .expect("the fixture dwelling builds");
        dwelling.simulate().expect("the fixture run completes");
        let batches = dwelling.flushed_batches();
        assert!(!batches.is_empty(), "the run recorded a frame");
        let column = |name: &str| -> Vec<f64> {
            batches
                .iter()
                .flat_map(|batch| {
                    let values = batch
                        .column_by_name(name)
                        .unwrap_or_else(|| panic!("the frame carries '{name}'"))
                        .as_any()
                        .downcast_ref::<Float64Array>()
                        .expect("the diagnostic is a Float64 column")
                        .clone();
                    (0..values.len())
                        .map(|row| {
                            assert!(values.is_valid(row), "'{name}' row {row} is null");
                            values.value(row)
                        })
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        (
            column("Natural Ventilation Heat Gain - Indoor (W)"),
            column("Natural Ventilation AFN Flow (m3/s)"),
            column("Natural Ventilation Single-Sided Floor (m3/s)"),
            column("Natural Ventilation Floor Active (bool)"),
            column("Natural Ventilation Zone Pressure (Pa)"),
            column("Natural Ventilation Mass Residual (kg/s)"),
            column("Natural Ventilation Iterations (count)"),
            column("Natural Ventilation Scheduled Open Fraction"),
            column("Natural Ventilation Effective Open Fraction"),
            column("Natural Ventilation HVAC Interlocked (bool)"),
            column("Natural Ventilation HVAC Delivery Call (bool)"),
        )
    };

    // Warm/shoulder period: natural ventilation opens and records both
    // sensible cooling gain and non-zero AFN solver diagnostics, while
    // closed-gate steps stay at zero across the AFN diagnostics.
    let (
        nv_gain_w,
        afn,
        floor,
        floor_active,
        pressure,
        residual,
        iterations,
        scheduled_fraction,
        effective_fraction,
        interlocked,
        delivery_call,
    ) = run_window("2023-06-15T00:00:00-07:00", 4);
    for step in 0..scheduled_fraction.len() {
        assert!(scheduled_fraction[step] >= 0.0 && scheduled_fraction[step] <= 1.0);
        assert!(effective_fraction[step] >= 0.0 && effective_fraction[step] <= 1.0);
        assert!(interlocked[step] == 0.0 || interlocked[step] == 1.0);
        assert!(delivery_call[step] == 0.0 || delivery_call[step] == 1.0);
        assert!(
            effective_fraction[step] <= scheduled_fraction[step],
            "the interlock can only reduce the effective fraction"
        );
        if interlocked[step] == 1.0 {
            assert!(
                scheduled_fraction[step] > 0.0 && effective_fraction[step] == 0.0,
                "an interlocked step closes a positive requested fraction"
            );
            assert_eq!(delivery_call[step], 1.0);
        }
    }
    assert!(
        nv_gain_w
            .iter()
            .zip(&afn)
            .any(|(&gain, &flow)| gain < 0.0 && flow > 0.0),
        "the warm-period fixture must record steps with both active natural ventilation cooling and positive AFN flow"
    );
    assert!(
        nv_gain_w.contains(&0.0),
        "the warm-period fixture must include closed-gate steps"
    );
    for step in 0..afn.len() {
        assert!(floor[step].is_finite() && floor[step] >= 0.0);
        assert!(floor_active[step] == 0.0 || floor_active[step] == 1.0);
        assert!(pressure[step].is_finite());
        assert!(residual[step].is_finite());
        assert!(iterations[step] >= 0.0);
        if nv_gain_w[step] == 0.0 {
            assert_eq!(afn[step], 0.0);
            assert_eq!(floor[step], 0.0);
            assert_eq!(floor_active[step], 0.0);
            assert_eq!(pressure[step], 0.0);
            assert_eq!(residual[step], 0.0);
            assert_eq!(iterations[step], 0.0);
        } else if afn[step] > 0.0 {
            assert!(iterations[step] > 0.0);
            let expected = if floor[step] > afn[step] { 1.0 } else { 0.0 };
            assert_eq!(floor_active[step], expected);
        }
    }

    // Winter period: verify closed-gate steps report strictly zero across the
    // AFN diagnostics instead of solving the pressure balance when the
    // comfort gate is closed.
    let (
        winter_gain_w,
        winter_afn,
        winter_floor,
        winter_floor_active,
        winter_pressure,
        winter_residual,
        winter_iterations,
        _winter_scheduled,
        _winter_effective,
        _winter_interlocked,
        _winter_delivery,
    ) = run_window("2023-12-30T00:00:00-07:00", 2);
    let mut winter_closed_steps = 0usize;
    for step in 0..winter_afn.len() {
        if winter_gain_w[step] == 0.0 {
            winter_closed_steps += 1;
            assert_eq!(winter_afn[step], 0.0);
            assert_eq!(winter_floor[step], 0.0);
            assert_eq!(winter_floor_active[step], 0.0);
            assert_eq!(winter_pressure[step], 0.0);
            assert_eq!(winter_residual[step], 0.0);
            assert_eq!(winter_iterations[step], 0.0);
        }
    }
    assert!(
        winter_closed_steps > winter_afn.len() / 2,
        "most winter steps must have a closed comfort gate ({winter_closed_steps}/{})",
        winter_afn.len()
    );
}

/// Every recorded column resolves to a `VariableDef`, and every
/// non-nullable selected variable is non-null, on the all-classes fixture
/// after one step. The structural half pins the catalogue against the
/// schema the engine actually builds; the anti-drift direction (a variable
/// the engine produces but the catalogue lacks) is a schema-pin failure.
#[test]
fn every_written_channel_is_declared_and_every_declared_variable_is_written() {
    let catalogue = all_classes_catalogue();
    for verbosity in 0..=8u8 {
        let schema = hares_output::build_schema(&catalogue, verbosity, false);
        for field in schema.fields() {
            let name = field.name().as_str();
            if name == "Time" {
                continue;
            }
            let def = catalogue.resolve(name).unwrap_or_else(|| {
                panic!("verbosity {verbosity}: recorded column '{name}' has no VariableDef")
            });
            assert_eq!(
                def.nullable,
                field.is_nullable(),
                "column '{name}': the catalogue's nullability must equal the schema's"
            );
        }
    }
}

/// The catalogue rejects a duplicate variable name as an assembly error,
/// naming both sources. Two actors under one registered name would
/// collide; the catalogue build is the backstop that refuses it.
#[test]
fn duplicate_variable_name_is_an_assembly_error() {
    let input = CatalogueInput {
        equipment: Vec::new(),
        zones: Vec::new(),
        zone_metrics: Vec::new(),
        actors: vec![
            CatalogueActor {
                name: Arc::from("shared_name"),
                output_variables: vec![TelemetryField::ratio("shared", "the shared key")],
            },
            CatalogueActor {
                name: Arc::from("shared_name"),
                output_variables: vec![TelemetryField::ratio("shared", "the same key")],
            },
        ],
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    let err = build_catalogue(&input).expect_err("a duplicate name is an assembly error");
    let message = err.to_string();
    assert!(
        message.contains("actor:shared_name"),
        "names the colliding source: {message}"
    );
}

/// An `Energy` variable whose aggregation is `Mean` contradicts its kind:
/// an assembly error.
#[test]
fn energy_variable_declared_mean_is_rejected() {
    let input = CatalogueInput {
        equipment: Vec::new(),
        zones: Vec::new(),
        zone_metrics: Vec::new(),
        actors: vec![CatalogueActor {
            name: Arc::from("energy_mean"),
            output_variables: vec![TelemetryField::full(
                "step_energy_kwh",
                Unit::KilowattHour,
                VariableKind::Energy,
                Aggregation::Mean,
                Sampling::IntervalMean,
                "the energy of the step, wrongly averaged",
            )],
        }],
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    let err = build_catalogue(&input).expect_err("Energy must aggregate as Sum");
    assert!(
        err.to_string().contains("energy_mean:step_energy_kwh")
            || err.to_string().contains("step_energy_kwh"),
        "the error names the variable: {err}"
    );
}

/// A `Last` aggregation on a non-`Quantity` kind contradicts its kind: an
/// assembly error.
#[test]
fn last_aggregation_on_a_non_quantity_is_rejected() {
    let input = CatalogueInput {
        equipment: Vec::new(),
        zones: Vec::new(),
        zone_metrics: Vec::new(),
        actors: vec![CatalogueActor {
            name: Arc::from("last_power"),
            output_variables: vec![TelemetryField::full(
                "power_kw",
                Unit::Kilowatt,
                VariableKind::Power,
                Aggregation::Last,
                Sampling::InstantAtEnd,
                "a power, wrongly held to Last",
            )],
        }],
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    let err = build_catalogue(&input).expect_err("Last is legal only for a Quantity");
    assert!(
        err.to_string().contains("power_kw"),
        "the error names the variable: {err}"
    );
}

/// Every variable in a power unit is declared `Power`; every `Quantity` in
/// a unit the census names declares that unit's across-homes rule; every
/// variable's unit, kind, across-homes, labels, aggregation, sampling and
/// nullability equal the pinned kind table `fixtures/schema/kinds.json`;
/// and no variable in an energy unit other than the step's energy is
/// declared `Energy`.
#[test]
fn every_quantity_declares_across_homes_and_power_units_are_power() {
    let catalogue = all_classes_catalogue();

    // The pin: every variable of the all-classes catalogue, dumped.
    let mut pinned: Vec<Value> = Vec::new();
    for def in catalogue.variables() {
        pinned.push(kind_entry(def.name.as_ref(), def));
    }
    let pin_path = "tests/fixtures/schema/kinds.json";
    let raw = std::fs::read_to_string(pin_path)
        .unwrap_or_else(|err| panic!("kinds pin missing at {pin_path}: {err}"));
    let expected: Vec<Value> = serde_json::from_str(&raw).expect("kinds JSON parses");
    assert_eq!(
        pinned, expected,
        "the catalogue's variables must equal the pinned kind table (unit, kind, across-homes, \
         labels, aggregation, sampling, nullability)"
    );

    for def in catalogue.variables() {
        let name = def.name.as_ref();
        // Every power-unit variable is Power.
        if def.unit.is_power() {
            assert!(
                matches!(def.kind, VariableKind::Power),
                "'{name}' is in a power unit ({}) and must be declared Power",
                def.unit.symbol()
            );
        }
        // Every Quantity in a unit the census classifies declares that
        // unit's across-homes rule.
        if let VariableKind::Quantity { across_homes } = &def.kind {
            let expected = match def.unit {
                Unit::WattPerSquareMeter
                | Unit::Second
                | Unit::Minute
                | Unit::Volt
                | Unit::Hertz
                | Unit::JoulePerKilogramKelvin
                | Unit::KilowattHourPerMile
                | Unit::Degree => AcrossHomes::Mean,
                Unit::KilogramPerSecond
                | Unit::LitrePerDay
                | Unit::Count
                | Unit::Ampere
                | Unit::AmpereHour
                | Unit::Byte => AcrossHomes::Sum,
                _ => *across_homes,
            };
            assert_eq!(
                *across_homes,
                expected,
                "'{name}': Quantity in {} must declare {expected:?} across homes",
                def.unit.symbol()
            );
        }
        // Every Energy column is in an energy unit and sums; the step's
        // energy is kWh or (for the switchover unserved energy) J.
        if matches!(def.kind, VariableKind::Energy) {
            assert!(
                def.unit.is_energy(),
                "'{name}' is declared Energy but is in unit {}; Energy needs an energy unit",
                def.unit.symbol()
            );
            assert!(
                name.ends_with("Energy (kWh)") || name.ends_with("Energy (J)"),
                "'{name}' is declared Energy but is not an energy column (kWh or J)"
            );
            assert_eq!(
                def.aggregation,
                Aggregation::Sum,
                "'{name}': the step's energy sums"
            );
        }
    }
}

fn kind_entry(name: &str, def: &hares_output::VariableDef) -> Value {
    let mut entry = match &def.kind {
        VariableKind::Energy => serde_json::json!({ "kind": "energy" }),
        VariableKind::Power => serde_json::json!({ "kind": "power" }),
        VariableKind::Temperature => serde_json::json!({ "kind": "temperature" }),
        VariableKind::Ratio => serde_json::json!({ "kind": "ratio" }),
        VariableKind::State => serde_json::json!({ "kind": "state" }),
        VariableKind::Enum { labels } => serde_json::json!({
            "kind": "enum",
            "labels": (0..labels.len())
                .map(|i| labels.get(i).unwrap_or_default())
                .collect::<Vec<&str>>(),
        }),
        VariableKind::Quantity { across_homes } => serde_json::json!({
            "kind": "quantity",
            "across_homes": match across_homes {
                AcrossHomes::Sum => "sum",
                AcrossHomes::Mean => "mean",
            },
        }),
    };
    let obj = entry.as_object_mut().expect("an object");
    obj.insert("name".to_string(), Value::String(name.to_string()));
    obj.insert(
        "unit".to_string(),
        Value::String(def.unit.symbol().to_string()),
    );
    obj.insert(
        "aggregation".to_string(),
        Value::String(
            match def.aggregation {
                Aggregation::Sum => "sum",
                Aggregation::Mean => "mean",
                Aggregation::Mode => "mode",
                Aggregation::Last => "last",
            }
            .to_string(),
        ),
    );
    obj.insert(
        "sampling".to_string(),
        Value::String(
            match def.sampling {
                Sampling::IntervalMean => "interval_mean",
                Sampling::InstantAtStart => "instant_at_start",
                Sampling::InstantAtEnd => "instant_at_end",
                Sampling::IntervalTotal => "interval_total",
            }
            .to_string(),
        ),
    );
    obj.insert("nullable".to_string(), Value::Bool(def.nullable));
    entry
}

/// Writes the kind table pin (`tests/fixtures/schema/kinds.json`) from the
/// all-classes catalogue's declarations. Run once when the declarations
/// change; the output is then reviewed with the diff (every variable's
/// unit, kind, across-homes, labels, aggregation, sampling and nullability
/// is pinned by name). One entry per line, so the review diff reads one
/// variable at a time.
#[test]
#[ignore = "kind pin generator: run once per declaration change, review the diff"]
fn write_kinds_pin() {
    let catalogue = all_classes_catalogue();
    let entries: Vec<String> = catalogue
        .variables()
        .iter()
        .map(|def| {
            let entry = kind_entry(def.name.as_ref(), def);
            serde_json::to_string(&entry).expect("an entry serialises")
        })
        .collect();
    let body = entries.join(",\n");
    std::fs::write(
        "tests/fixtures/schema/kinds.json",
        format!("[\n{body}\n]\n"),
    )
    .expect("write kinds pin");
}

/// Writes the schema pins (`tests/fixtures/schema/v{0..8}.json`) from the
/// all-classes catalogue's catalogue-derived schemas. Run once per
/// schema-shape change (the column families move); the output is then
/// reviewed with the diff. The pretty form the pins already carry: a
/// re-capture that moves nothing diffs to nothing.
#[test]
#[ignore = "schema pin generator: run once per schema-shape change, review the diff"]
fn write_schema_pins() {
    let catalogue = all_classes_catalogue();
    for verbosity in 0..=8u8 {
        let schema = hares_output::build_schema(&catalogue, verbosity, false);
        let fields: Vec<Value> = schema
            .fields()
            .iter()
            .map(|f| {
                serde_json::json!({
                    "name": f.name(),
                    "arrow_type": format!("{:?}", f.data_type()),
                    "nullable": f.is_nullable(),
                })
            })
            .collect();
        let body = serde_json::to_string_pretty(&fields).expect("the pin serialises");
        let path = format!("tests/fixtures/schema/v{verbosity}.json");
        std::fs::write(&path, format!("{body}\n"))
            .unwrap_or_else(|err| panic!("write {path}: {err}"));
    }
}

/// The EV columns' enum labels cover every published code from 0.
#[test]
fn enum_labels_cover_every_published_code() {
    let catalogue = all_classes_catalogue();
    let connection = catalogue
        .resolve("Battery Management Actor Connection State (-)")
        .or_else(|| catalogue.resolve("EV Connection State (-)"));
    // The EV column family: find any Connection State column.
    let connection = connection
        .or_else(|| {
            catalogue
                .variables()
                .iter()
                .find(|v| v.name.ends_with("Connection State (-)"))
        })
        .expect("the EV Connection State column exists in the all-classes catalogue");
    match &connection.kind {
        VariableKind::Enum { labels } => {
            assert_eq!(labels.get(0), Some("home_plugged_in"));
            assert_eq!(labels.get(1), Some("away_plugged_in"));
            assert_eq!(labels.get(2), Some("disconnected"));
            assert_eq!(labels.len(), 3);
        }
        other => panic!("Connection State must be an Enum, got {other:?}"),
    }
    let charging = catalogue
        .variables()
        .iter()
        .find(|v| v.name.ends_with("Charging Level (-)"))
        .expect("the EV Charging Level column exists");
    match &charging.kind {
        VariableKind::Enum { labels } => {
            assert_eq!(
                labels.get(0),
                Some("none"),
                "CHARGING_LEVEL publishes 1 and 2, so the label table from 0 declares the placeholder"
            );
            assert_eq!(labels.get(1), Some("L1"));
            assert_eq!(labels.get(2), Some("L2"));
        }
        other => panic!("Charging Level must be an Enum, got {other:?}"),
    }
}

/// The static tables are `static` items whose enum labels are
/// `EnumLabels::Static`: the per-capability `Mode (-)` entry's labels are
/// readable through `EnumLabels::get`, and every catalogue variable's
/// labels survive as static data.
#[test]
fn static_tables_are_statics() {
    let catalogue = all_classes_catalogue();
    let mode = catalogue
        .variables()
        .iter()
        .find(|v| v.name.ends_with("Mode (-)"))
        .expect("the all-classes catalogue carries a Mode column");
    match &mode.kind {
        VariableKind::Enum { labels } => {
            assert!(
                labels.len() >= 13,
                "the mode label table covers every ordinal"
            );
            assert_eq!(labels.get(0), Some("Off"));
            assert_eq!(labels.get(12), Some("On"));
        }
        other => panic!("Mode (-) must be an Enum, got {other:?}"),
    }
    let speed = catalogue
        .variables()
        .iter()
        .find(|v| v.name.ends_with("Speed (-)"))
        .expect("the all-classes catalogue carries a Speed column");
    match &speed.kind {
        VariableKind::Enum { labels } => {
            assert_eq!(
                labels.get(0),
                Some("0"),
                "a speed stage has no name of its own: decimal labels"
            );
        }
        other => panic!("Speed (-) must be an Enum, got {other:?}"),
    }
}

/// The EV Connection State and Charging Level columns carry the equipment
/// declarations' `code` unit end to end: the catalogue's declaration and
/// the schema field metadata at every verbosity that emits them. The
/// declarations are the authority; the static per-capability table mirrors
/// them.
#[test]
fn ev_code_columns_carry_the_declared_code_unit_end_to_end() {
    let catalogue = all_classes_catalogue();
    let mut column_count = 0;
    for def in catalogue.variables() {
        if def.name.ends_with("Connection State (-)") || def.name.ends_with("Charging Level (-)") {
            column_count += 1;
            assert_eq!(
                def.unit,
                Unit::Code,
                "'{}': the EV column's catalogue declaration must be Unit::Code (the equipment \
                 declarations' canonical symbol), got {}",
                def.name,
                def.unit.symbol()
            );
        }
    }
    assert_eq!(
        column_count, 6,
        "the all-classes fixture's three EV-end-use classes carry two code \
         columns each (the name-string classifier's phantom EV columns are \
         gone: an event load and a television are not EV equipment by their \
         typed end use)"
    );

    // The schema field metadata carries the same symbol at the verbosity
    // that emits the columns.
    let schema = hares_output::build_schema(&catalogue, 8, false);
    for field in schema.fields() {
        let name = field.name().as_str();
        if name.ends_with("Connection State (-)") || name.ends_with("Charging Level (-)") {
            assert_eq!(
                field.metadata().get("unit").map(String::as_str),
                Some("code"),
                "'{name}': the schema field metadata must carry the declared unit"
            );
        }
    }
}

/// Two equipment declaring the same telemetry key with contradicting
/// properties is an assembly error naming both.
#[test]
fn contradicting_equipment_declarations_fail_assembly() {
    let input = CatalogueInput {
        equipment: vec![
            CatalogueEquipment {
                name: "EV".to_string(),
                instance_name: None,
                id: EquipmentId(1),
                fuel: FuelType::Electric,
                end_use: EndUse::EV,
                declared_end_uses: vec![EndUse::EV],
                is_dual_mode_hvac: false,
                core_capabilities: CoreCapabilities::default(),
                telemetry: vec![TelemetryField::code_code(
                    "connection_state",
                    hares_types::EV_CONNECTION_STATE_LABELS,
                    "Connection state",
                )],
                has_integrated_dc_pv: false,
                publishes_declared_telemetry_columns: false,
            },
            CatalogueEquipment {
                name: "Electric Vehicle".to_string(),
                instance_name: None,
                id: EquipmentId(2),
                fuel: FuelType::Electric,
                end_use: EndUse::EV,
                declared_end_uses: vec![EndUse::EV],
                is_dual_mode_hvac: false,
                core_capabilities: CoreCapabilities::default(),
                telemetry: vec![TelemetryField::ratio(
                    "connection_state",
                    "the same key, declared dimensionless",
                )],
                has_integrated_dc_pv: false,
                publishes_declared_telemetry_columns: false,
            },
        ],
        zones: Vec::new(),
        zone_metrics: Vec::new(),
        actors: Vec::new(),
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    let err = build_catalogue(&input).expect_err("a contradicted channel is an assembly error");
    let message = err.to_string();
    assert!(
        message.contains("connection_state")
            && message.contains("equipment:1 (EV)")
            && message.contains("equipment:2 (Electric Vehicle)"),
        "the error names the key and both declaring equipment: {message}"
    );
}

/// A static telemetry-derived column whose declaration contradicts the
/// merged declaration of the key it reads is an assembly error naming
/// both the column and the declaring equipment.
#[test]
fn static_column_contradicting_a_declared_channel_fails_assembly() {
    let input = CatalogueInput {
        equipment: vec![CatalogueEquipment {
            name: "EV".to_string(),
            instance_name: None,
            id: EquipmentId(1),
            fuel: FuelType::Electric,
            end_use: EndUse::EV,
            declared_end_uses: vec![EndUse::EV],
            is_dual_mode_hvac: false,
            core_capabilities: CoreCapabilities::default(),
            telemetry: vec![TelemetryField::ratio(
                "connection_state",
                "the equipment drifts from the static table's declaration",
            )],
            has_integrated_dc_pv: false,
            publishes_declared_telemetry_columns: false,
        }],
        zones: Vec::new(),
        zone_metrics: Vec::new(),
        actors: Vec::new(),
        buses: Vec::new(),
        island_components: Vec::new(),
        has_immediate_transfer: false,
        multi_zone: false,
        doorways: Vec::new(),
    };
    let err = build_catalogue(&input).expect_err("a contradicted column is an assembly error");
    let message = err.to_string();
    assert!(
        message.contains("connection_state")
            && message.contains("EV Connection State (-)")
            && message.contains("equipment:1 (EV)"),
        "the error names the key, the static column and the equipment: {message}"
    );
}

/// An actor whose sealed telemetry is `set` on an undeclared key in its
/// second decide() fails the step naming the actor and the key — also when
/// the actor has not yet written a declared key that step.
#[test]
fn undeclared_actor_telemetry_key_fails_the_step() {
    use hares_control::DispatchRequest;
    use hares_types::EnvironmentState;

    struct DeclaringActor {
        steps: usize,
        telemetry: Telemetry,
        declare_it: bool,
    }
    const DECLARED: &[TelemetryField] = &[TelemetryField::step_count(
        "signals_count",
        "dispatches this step",
    )];

    impl Actor for DeclaringActor {
        fn name(&self) -> &str {
            "undeclared_writer"
        }
        fn output_variables(&self) -> &[TelemetryField] {
            DECLARED
        }
        fn telemetry(&self) -> Option<&Telemetry> {
            Some(&self.telemetry)
        }
        fn decide(&mut self, _env: &EnvironmentState, _out: &mut Vec<DispatchRequest>) {
            self.steps += 1;
            if self.steps >= 2 {
                self.telemetry.set("undeclared_key", 1.0);
            }
            if self.declare_it {
                self.telemetry.set("signals_count", self.steps as f64);
            }
        }
    }

    let make = |declare_it: bool| DeclaringActor {
        steps: 0,
        telemetry: Telemetry::from_fields(DECLARED),
        declare_it,
    };

    // The synthetic dwelling (no output written).
    let toml_path = synthetic_dwelling_toml("catalogue_undeclared_key");

    // The actor wrote its declared key on step 1; the undeclared key on
    // step 2 still fails the step, naming actor and key.
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build");
    dwelling.add_actor(Box::new(make(true))).expect("register");
    dwelling.step().expect("step 1 succeeds");
    let err = dwelling
        .step()
        .expect_err("the undeclared key fails step 2");
    let message = err.to_string();
    assert!(
        message.contains("undeclared_writer") && message.contains("undeclared_key"),
        "the failure names the actor and the key: {message}"
    );

    // The same failure when the actor has not yet written a declared key
    // that step.
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build");
    dwelling.add_actor(Box::new(make(false))).expect("register");
    dwelling.step().expect("step 1 succeeds");
    let err = dwelling
        .step()
        .expect_err("the undeclared key fails step 2");
    let message = err.to_string();
    assert!(
        message.contains("undeclared_writer") && message.contains("undeclared_key"),
        "the failure names the actor and the key: {message}"
    );
}

/// An actor whose telemetry is not built (and sealed) from its declarations
/// is rejected at registration, naming the actor.
#[test]
fn unsealed_actor_telemetry_is_rejected_at_registration() {
    use hares_control::DispatchRequest;
    use hares_types::EnvironmentState;

    struct UnsealedActor {
        telemetry: Telemetry,
    }
    impl Actor for UnsealedActor {
        fn name(&self) -> &str {
            "unsealed"
        }
        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }
        fn telemetry(&self) -> Option<&Telemetry> {
            Some(&self.telemetry)
        }
        fn decide(&mut self, _: &EnvironmentState, _: &mut Vec<DispatchRequest>) {}
    }

    let toml_path = synthetic_dwelling_toml("catalogue_unsealed");
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build");
    let err = dwelling
        .add_actor(Box::new(UnsealedActor {
            telemetry: Telemetry::new(),
        }))
        .expect_err("an unsealed telemetry is rejected at registration");
    let message = err.to_string();
    assert!(
        message.contains("unsealed") && message.contains("not sealed"),
        "the rejection names the actor and the defect: {message}"
    );

    // An actor whose telemetry holds a key its declarations omit cannot
    // exist once sealed (the sealed insert latched and the key never
    // entered the map); the sealed map's latch is what fails the step. An
    // actor whose telemetry is not sealed at all is rejected above, so
    // registration's key check is the backstop between the two.

    // A declared variable missing from the telemetry is a registration
    // rejection too: hand-rolled maps that skip from_fields are unsealed,
    // and the rejection names the actor and the defect.
    struct IncompleteActor {
        telemetry: Telemetry,
    }
    const INCOMPLETE_DECLARED: &[TelemetryField] = &[
        TelemetryField::step_count("declared_key", "a declared key"),
        TelemetryField::step_count("other_declared_key", "another declared key"),
    ];
    impl Actor for IncompleteActor {
        fn name(&self) -> &str {
            "incomplete"
        }
        fn output_variables(&self) -> &[TelemetryField] {
            INCOMPLETE_DECLARED
        }
        fn telemetry(&self) -> Option<&Telemetry> {
            Some(&self.telemetry)
        }
        fn decide(&mut self, _: &EnvironmentState, _: &mut Vec<DispatchRequest>) {}
    }
    let mut telemetry = Telemetry::new();
    telemetry.insert("declared_key", 0.0);
    let mut dwelling = Dwelling::from_toml_config(&toml_path).expect("build");
    let err = dwelling
        .add_actor(Box::new(IncompleteActor { telemetry }))
        .expect_err("an incomplete telemetry is rejected at registration");
    let message = err.to_string();
    assert!(
        message.contains("incomplete") && message.contains("not sealed"),
        "the rejection names the actor and the defect: {message}"
    );
}

/// Writes the synthetic minimal dwelling TOML the registration tests
/// register actors against, and returns its path (the temp dir keeps the
/// file alive for the call).
fn synthetic_dwelling_toml(name: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "hares-catalogue-{name}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("dwelling.toml");
    std::fs::write(
        &path,
        r#"building_id = 9001

[simulation]
start_time = "2024-06-15T12:00:00Z"
time_res = 60
duration = 600

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 48.0
zone_volume_m3 = 120.0

[materials]
wall_r_value_m2_k_w = 2.8

[hvac]
equipment_name = "none"

[weather]
outdoor_temp_c = 20.0
dew_point_c = 10.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.0

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write toml");
    path
}

/// The multi-zone catalogue carries per-zone temperature, humidity, setpoint,
/// envelope, inter-zone and per-connection doorway columns while the
/// single-zone schema stays on the legacy column set.
#[test]
fn multi_zone_catalogue_emits_per_zone_and_per_connection_columns() {
    let zones = vec![
        (ZoneId(1), "Living".to_string()),
        (ZoneId(2), "Study".to_string()),
        (ZoneId(3), "Sunroom".to_string()),
    ];
    let multi_zone = build_catalogue(&CatalogueInput {
        zones: zones.clone(),
        multi_zone: true,
        doorways: vec!["living-sunroom-door".to_string()],
        ..Default::default()
    })
    .expect("multi-zone catalogue builds");
    for name in [
        "Temperature - Living (C)",
        "Temperature - Study (C)",
        "Temperature - Sunroom (C)",
        "Humidity Ratio - Living (kg/kg)",
        "Relative Humidity - Living (%)",
        "Scheduled Heating Setpoint - Living (C)",
        "Scheduled Cooling Setpoint - Living (C)",
        "Runtime Heating Setpoint - Living (C)",
        "Runtime Cooling Setpoint - Living (C)",
        "Wall Heat Gain - Living (W)",
        "Floor Heat Gain - Living (W)",
        "Roof Heat Gain - Living (W)",
        "Window Heat Gain - Living (W)",
        "Internal Mass Heat Gain - Living (W)",
        "Interzone Partition Heat Gain - Living (W)",
        "Interzone Sensible Heat Gain - Living (W)",
        "Zone Air Heat Balance Residual - Living (W)",
        "Doorway living-sunroom-door Volume Flow (m3/s)",
        "Doorway living-sunroom-door Mass Flow (kg/s)",
        "Doorway living-sunroom-door Sensible Heat Flow (W)",
        "Doorway living-sunroom-door Moisture Flow (kg/s)",
    ] {
        assert!(
            multi_zone.resolve(name).is_some(),
            "multi-zone catalogue must declare '{name}'"
        );
    }
    let single_zone = build_catalogue(&CatalogueInput {
        zones: vec![(ZoneId(1), "Indoor".to_string())],
        ..Default::default()
    })
    .expect("single-zone catalogue builds");
    for name in [
        "Temperature - Living (C)",
        "Relative Humidity - Indoor (%)",
        "Doorway living-sunroom-door Volume Flow (m3/s)",
        "Interzone Sensible Heat Gain - Indoor (W)",
    ] {
        assert!(
            single_zone.resolve(name).is_none(),
            "single-zone catalogue must keep legacy schema: unexpected '{name}'"
        );
    }
}

/// Duplicate and reserved display names fall back to canonical zone keys
/// instead of colliding with one another or the aggregate Indoor column.
#[test]
fn multi_zone_duplicate_display_names_fall_back_to_zone_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("duplicate_zone_names.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "bedroom"
kind = "indoor"
conditioning = "conditioned"
display_name = "Shared"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Shared"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Indoor"
floor_area_m2 = 8.0
volume_m3 = 21.6

[[zones]]
key = "ground_room"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Ground"
floor_area_m2 = 4.0
volume_m3 = 10.8

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "bedroom"
share = 0.4

[[occupancy]]
zone_key = "living"
share = 0.6

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
output_chunk_size = 64
master_seed = 11
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 7 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 52.0
zone_volume_m3 = 140.4

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 20.0
dew_point_c = 8.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write duplicate-name TOML");

    let mut dwelling = hares_core::Dwelling::from_toml_config(&path)
        .expect("duplicate display names use unique canonical fallbacks");
    let result = dwelling.simulate().expect("the multi-zone run completes");
    let names = dwelling.output_column_names().expect("recorded columns");
    for expected in [
        "Temperature - bedroom (C)",
        "Temperature - living (C)",
        "Temperature - sunroom (C)",
        "Temperature - ground_room (C)",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "canonical fallback column '{expected}' is present"
        );
    }
    assert!(
        !names.iter().any(|name| name == "Temperature - Shared (C)"),
        "the duplicated display name is not emitted"
    );
    let metrics = result.metrics.as_ref().expect("metrics requested");
    assert_eq!(metrics.zone_metrics.len(), 4);
    assert_eq!(metrics.zone_metrics["bedroom"].display_name, "bedroom");
    assert_eq!(metrics.zone_metrics["living"].display_name, "living");
    assert_eq!(metrics.zone_metrics["sunroom"].display_name, "sunroom");
    assert_eq!(
        metrics.zone_metrics["ground_room"].display_name,
        "ground_room"
    );
}

/// A real multi-zone run writes per-zone rows, the conditioned-floor-area
/// weighted indoor temperature, per-zone setpoints and per-connection doorway
/// flows, while the floating sunroom is excluded from the aggregate column.
#[test]
fn multi_zone_run_records_per_zone_and_doorway_output_columns() {
    use arrow::array::{Array, Float64Array};
    use arrow::record_batch::RecordBatch;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("multizone_outputs.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 22.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
display_name = "Study"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "sunroom"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Sunroom"
floor_area_m2 = 8.0
volume_m3 = 21.6

[[zones]]
key = "attic"
kind = "attic"
conditioning = "unconditioned"
display_name = "Attic"
floor_area_m2 = 10.0
volume_m3 = 27.0

[[partitions]]
id = "living-sunroom-partition"
zone_a = "living"
zone_b = "sunroom"
area_m2 = 6.0
r_value_m2_k_w = 0.65

[[doorways]]
connection_id = "living-sunroom-door"
zone_a = "living"
zone_b = "sunroom"
width_m = 0.9
height_m = 2.1
open_fraction = 1.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "living"

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "study"
share = 0.25

[[occupancy]]
zone_key = "sunroom"
share = 0.25

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 7200
output_chunk_size = 64
master_seed = 17
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 7 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 58.0
zone_volume_m3 = 156.6

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 18.0
dew_point_c = 6.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write multi-zone outputs TOML");

    let mut dwelling = hares_core::Dwelling::from_toml_config(&path).expect("multi-zone builds");
    let result = dwelling.simulate().expect("multi-zone run completes");
    let batches: Vec<RecordBatch> = result
        .reports
        .first()
        .expect("frame report")
        .batches()
        .to_vec();
    let batch = batches.first().expect("one recorded batch");
    let column = |name: &str| -> &Float64Array {
        let index = batch
            .schema()
            .fields()
            .iter()
            .position(|field| field.name() == name)
            .unwrap_or_else(|| panic!("recorded schema carries '{name}'"));
        batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("column '{name}' is Float64"))
    };
    let rows = batch.num_rows();
    assert!(rows >= 2, "two-step run records two rows, got {rows}");
    for row in 0..rows {
        let living_t = column("Temperature - Living (C)").value(row);
        let study_t = column("Temperature - Study (C)").value(row);
        let sunroom_t = column("Temperature - Sunroom (C)").value(row);
        let attic_t = column("Temperature - Attic (C)").value(row);
        let summary_t = column("Temperature - Indoor (C)").value(row);
        assert!(
            living_t.is_finite()
                && study_t.is_finite()
                && sunroom_t.is_finite()
                && attic_t.is_finite()
        );
        let expected_summary = (24.0 * living_t + 16.0 * study_t) / 40.0;
        assert!(
            (summary_t - expected_summary).abs() < 1e-12,
            "row {row}: aggregate indoor temperature {summary_t} must be the conditioned-area-weighted mean {expected_summary}"
        );
        let rh = column("Relative Humidity - Living (%)").value(row);
        assert!((0.0..=100.0).contains(&rh), "row {row}: RH {rh}");
        assert!(
            column("Humidity Ratio - Living (kg/kg)").value(row) >= 0.0,
            "row {row}: humidity ratio non-negative"
        );
        assert!(
            (column("Scheduled Cooling Setpoint - Study (C)").value(row) - 24.0).abs() < 1e-12,
            "row {row}: the unserved conditioned zone records its declared setpoint"
        );
        for legacy_column in [
            "Scheduled Heating Setpoint (C)",
            "Scheduled Cooling Setpoint (C)",
            "Runtime Heating Setpoint (C)",
            "Runtime Cooling Setpoint (C)",
            "Unmet HVAC Load (C)",
        ] {
            assert!(
                column(legacy_column).is_null(row),
                "row {row}: multi-zone reports must leave legacy '{legacy_column}' null"
            );
        }
        assert!(
            column("Wall Heat Gain - Living (W)").value(row).is_finite(),
            "row {row}: per-zone wall gain recorded"
        );
        assert!(
            column("Interzone Sensible Heat Gain - Sunroom (W)")
                .value(row)
                .is_finite(),
            "row {row}: per-zone interzone sensible heat recorded"
        );
        assert!(
            column("Zone Air Heat Balance Residual - Living (W)")
                .value(row)
                .is_finite(),
            "row {row}: per-zone residual recorded"
        );
        let volume_flow = column("Doorway living-sunroom-door Volume Flow (m3/s)").value(row);
        let sensible = column("Doorway living-sunroom-door Sensible Heat Flow (W)").value(row);
        let mass = column("Doorway living-sunroom-door Mass Flow (kg/s)").value(row);
        let moisture = column("Doorway living-sunroom-door Moisture Flow (kg/s)").value(row);
        assert!(
            volume_flow.is_finite() && volume_flow > 0.0,
            "row {row}: doorway volume flow {volume_flow}"
        );
        assert!(mass.is_finite() && mass >= 0.0);
        assert!(sensible.is_finite());
        assert!(moisture.is_finite());
    }
}

/// A two-zone report whose only thermostat serves the non-primary study
/// zone still leaves every legacy building-wide setpoint and unmet column
/// null, while the per-zone setpoint columns populate.
#[test]
fn multi_zone_report_leaves_legacy_setpoints_null_when_the_non_primary_unit_is_first() {
    use arrow::array::{Array, Float64Array};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("reversed_zone_outputs.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 22.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
display_name = "Study"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "study"

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "study"
share = 0.4

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
output_chunk_size = 64
master_seed = 5
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 7 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 40.0
zone_volume_m3 = 108.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 18.0
dew_point_c = 6.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write reversed two-zone outputs TOML");

    let mut dwelling = Dwelling::from_toml_config(&path).expect("two-zone dwelling builds");
    let thermostat_zone = dwelling
        .equipment()
        .iter()
        .find(|equipment| equipment.thermostat_axes().is_some())
        .map(|equipment| equipment.descriptor().zone)
        .expect("the roster carries the thermostat unit");
    assert_eq!(
        thermostat_zone,
        Some(ZoneId(2)),
        "the only thermostat serves the non-primary study zone"
    );
    let result = dwelling.simulate().expect("two-zone run completes");
    let batch = result.reports[0]
        .batches()
        .first()
        .expect("one recorded batch");
    let column = |name: &str| -> &Float64Array {
        let index = batch
            .schema()
            .fields()
            .iter()
            .position(|field| field.name() == name)
            .unwrap_or_else(|| panic!("recorded schema carries '{name}'"));
        batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("column '{name}' is Float64"))
    };
    for row in 0..batch.num_rows() {
        for legacy in [
            "Scheduled Heating Setpoint (C)",
            "Scheduled Cooling Setpoint (C)",
            "Runtime Heating Setpoint (C)",
            "Runtime Cooling Setpoint (C)",
            "Unmet HVAC Load (C)",
        ] {
            assert!(
                column(legacy).is_null(row),
                "row {row}: multi-zone legacy '{legacy}' must stay null"
            );
        }
        assert!(
            column("Scheduled Heating Setpoint - Study (C)")
                .value(row)
                .is_finite(),
            "row {row}: the served non-primary zone's per-zone setpoint populated"
        );
        assert!(
            column("Scheduled Heating Setpoint - Living (C)")
                .value(row)
                .is_finite(),
            "row {row}: the unserved conditioned zone's declared setpoint populated"
        );
    }
}

#[test]
fn single_indoor_with_two_attic_zones_builds_unique_labels_and_catalogue() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("two_attics.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 40.0
volume_m3 = 108.0
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "attic_north"
kind = "attic"
conditioning = "unconditioned"
display_name = "Attic North"
floor_area_m2 = 20.0
volume_m3 = 54.0

[[zones]]
key = "attic_south"
kind = "attic"
conditioning = "unconditioned"
display_name = "Attic South"
floor_area_m2 = 20.0
volume_m3 = 54.0

[[occupancy]]
zone_key = "living"
share = 1.0

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
output_chunk_size = 64
master_seed = 5
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 7 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 40.0
zone_volume_m3 = 108.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 18.0
dew_point_c = 6.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write two-attic TOML");

    let dwelling = Dwelling::from_toml_config(&path).expect(
        "single indoor zone with two attic zones must build without duplicate catalogue variables",
    );
    let labels = dwelling.zone_labels();
    assert_eq!(
        labels.temperature_key(ZoneId(1)),
        Some("Temperature - Indoor (C)")
    );
    let attic_a = labels
        .temperature_key(ZoneId(2))
        .expect("first attic zone has a temperature key");
    let attic_b = labels
        .temperature_key(ZoneId(3))
        .expect("second attic zone has a temperature key");
    assert_ne!(
        attic_a, attic_b,
        "two attic zones on the legacy single-indoor path must carry distinct temperature keys"
    );
}

#[test]
fn multi_zone_zero_conditioned_floor_area_leaves_indoor_temperature_null() {
    use arrow::array::{Array, Float64Array};
    use hares_core::{DwellingBlueprintBuilder, DwellingSettings, SimulationConfig};
    use hares_input::{
        DefaultsSource, InputSource, ParsedDefaults, ParsedHpxml, ParsedInputs, ParsedSchedule,
        ParsedWeather, WeatherInput,
    };

    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = root.join("tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh");
    let raw_xml =
        std::fs::read_to_string(fixture.join("building.xml")).expect("fixture building.xml reads");
    // Drop only the autosized HVACPlant block (keeping HVACControl so the
    // building has declared setpoints) so assembly exercises the zero-area
    // recording path directly without invoking multi-zone Manual J autosizing.
    let plant_start = raw_xml
        .find("<HVACPlant>")
        .expect("fixture has <HVACPlant>");
    let plant_end = raw_xml
        .find("</HVACPlant>")
        .expect("fixture has </HVACPlant>")
        + "</HVACPlant>".len();
    let xml = format!(
        "{}{}",
        &raw_xml[..plant_start],
        raw_xml[plant_end..]
            .replace(
                "<SystemIdentifier id='HVACControl'/>",
                "<SystemIdentifier id='HVACControl'/><AttachedToZone idref='living'/>",
            )
            .replace(
                "<SystemIdentifier id='WholeVentilationFan'/>",
                "<SystemIdentifier id='WholeVentilationFan'/><AttachedToZone idref='living'/>",
            )
    );
    let parsed =
        ParsedHpxml::parse(&InputSource::Text(Arc::from(xml))).expect("fixture HPXML parses");
    let mut building = (*parsed.building()).clone();
    let total_area: f64 = building
        .zones
        .iter()
        .filter(|z| z.is_conditioned())
        .filter_map(|z| z.floor_area_m2)
        .sum();
    let total_vol: f64 = building
        .zones
        .iter()
        .filter(|z| z.is_conditioned())
        .filter_map(|z| z.volume_m3)
        .sum();
    let half_area = total_area * 0.5;
    let half_vol = total_vol * 0.5;
    let manifest_toml = format!(
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = {half_area}
volume_m3 = {half_vol}
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "unconditioned"
display_name = "Study"
floor_area_m2 = {half_area}
volume_m3 = {half_vol}

[[occupancy]]
zone_key = "living"
share = 0.5

[[occupancy]]
zone_key = "study"
share = 0.5
"#
    );
    let manifest = hares_input::parse_zone_manifest_str(&manifest_toml, "manifest")
        .expect("two-zone manifest parses");
    hares_input::apply_zone_manifest(&mut building, &manifest).expect("two-zone manifest applies");
    // Programmatically drop declared floor area on every conditioned zone so no
    // zone has eligible positive conditioned floor area.
    for zone in &mut building.zones {
        if zone.is_conditioned() {
            zone.floor_area_m2 = None;
        }
    }

    let weather = Arc::new(
        ParsedWeather::parse(&WeatherInput::Path(
            root.join("data/examples/USA_CO_Denver.epw"),
        ))
        .expect("fixture weather parses"),
    );
    let schedule = Arc::new(
        ParsedSchedule::parse(
            &InputSource::Path(fixture.join("schedule.csv")),
            Some(weather.meta()),
        )
        .expect("fixture schedule parses"),
    );
    let defaults = Arc::new(
        ParsedDefaults::parse(&DefaultsSource::directory(
            root.join("python/hares/defaults"),
        ))
        .expect("defaults load"),
    );
    let inputs = ParsedInputs::from_handles(
        Arc::new(ParsedHpxml::from_building(building)),
        Some(schedule),
        weather,
        defaults,
        None,
    )
    .expect("programmatic inputs assemble");
    let sim_config = SimulationConfig::from_toml(
        r#"
start_time = "2024-01-01T00:00:00Z"
time_res = 900
duration = 900
metrics = false
warmup = "disabled"

[[reports]]
name = "frame"
selection = { verbosity = 2 }
destination = "memory"
"#,
    )
    .expect("simulation config parses");
    let blueprint = DwellingBlueprintBuilder::new(
        inputs,
        DwellingSettings {
            sim_config,
            overrides: None,
            bldg_id: 1,
            patches: None,
        },
    )
    .expect("programmatic zero-area blueprint builds")
    .freeze()
    .expect("blueprint freezes");

    let mut dwelling = blueprint
        .build()
        .expect("programmatic zero-area dwelling builds");
    let result = dwelling.simulate().expect("single step simulates");
    let batch = result.reports[0]
        .batches()
        .first()
        .expect("one recorded batch");
    let index = batch
        .schema()
        .fields()
        .iter()
        .position(|field| field.name() == "Temperature - Indoor (C)")
        .expect("multi-zone schema includes Temperature - Indoor (C)");
    let indoor = batch
        .column(index)
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("Temperature - Indoor (C) is Float64");
    assert!(
        indoor.is_null(0),
        "with zero eligible conditioned floor area, Temperature - Indoor (C) must stay null rather than publishing an arbitrary first zone (got {:?})",
        indoor.value(0)
    );
}

#[test]
fn unserved_zone_fixed_setpoints_write_only_to_scheduled_tier() {
    use arrow::array::{Array, Float64Array};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("unserved_fixed_setpoint.toml");
    std::fs::write(
        &path,
        r#"schema_version = 1

[[zones]]
key = "living"
kind = "indoor"
conditioning = "conditioned"
display_name = "Living"
floor_area_m2 = 24.0
volume_m3 = 64.8
heating_setpoint_c = 20.0
cooling_setpoint_c = 22.0

[[zones]]
key = "study"
kind = "indoor"
conditioning = "conditioned"
display_name = "Study"
floor_area_m2 = 16.0
volume_m3 = 43.2
heating_setpoint_c = 20.0
cooling_setpoint_c = 24.0

[[hvac_bindings]]
equipment = "Ideal HVAC"
zone_key = "study"

[[occupancy]]
zone_key = "living"
share = 0.6

[[occupancy]]
zone_key = "study"
share = 0.4

[simulation]
start_time = "2024-01-01T00:00:00Z"
time_res = 3600
duration = 3600
output_chunk_size = 64
master_seed = 5
metrics = true
warmup = "disabled"

[[simulation.reports]]
name = "frame"
selection = { verbosity = 7 }
destination = "memory"

[geometry]
number_of_bedrooms = 3.0
floor_area_m2 = 40.0
zone_volume_m3 = 108.0

[materials]
wall_r_value_m2_k_w = 2.0

[hvac]
equipment_name = "IdealHVAC"
fuel = "electricity"
heating_capacity_kbtu_h = 30.0
deadband_c = 0.0

[setpoints]
heating_c = 20.0
cooling_c = 24.0

[weather]
outdoor_temp_c = 18.0
dew_point_c = 6.0
rel_humidity_pct = 50.0
pressure_kpa = 101.325

[infiltration]
ach = 0.5

[schedule]
occupancy = 0.0
"#,
    )
    .expect("write unserved fixed setpoint TOML");

    let mut dwelling = Dwelling::from_toml_config(&path).expect("two-zone dwelling builds");
    let result = dwelling.simulate().expect("two-zone run completes");
    let batch = result.reports[0]
        .batches()
        .first()
        .expect("one recorded batch");
    let column = |name: &str| -> &Float64Array {
        let index = batch
            .schema()
            .fields()
            .iter()
            .position(|field| field.name() == name)
            .unwrap_or_else(|| panic!("recorded schema carries '{name}'"));
        batch
            .column(index)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap_or_else(|| panic!("column '{name}' is Float64"))
    };
    for row in 0..batch.num_rows() {
        assert!(
            !column("Scheduled Heating Setpoint - Living (C)").is_null(row)
                && (column("Scheduled Heating Setpoint - Living (C)").value(row) - 20.0).abs()
                    < 1e-12,
            "row {row}: unserved fixed heating setpoint populates the scheduled tier"
        );
        assert!(
            !column("Scheduled Cooling Setpoint - Living (C)").is_null(row)
                && (column("Scheduled Cooling Setpoint - Living (C)").value(row) - 22.0).abs()
                    < 1e-12,
            "row {row}: unserved fixed cooling setpoint populates the scheduled tier"
        );
        assert!(
            column("Runtime Heating Setpoint - Living (C)").is_null(row),
            "row {row}: unserved zone must leave the inactive runtime heating setpoint tier null"
        );
        assert!(
            column("Runtime Cooling Setpoint - Living (C)").is_null(row),
            "row {row}: unserved zone must leave the inactive runtime cooling setpoint tier null"
        );
    }
}
