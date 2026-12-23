//! Assembled-Dwelling companion interlock tests: the overlap-only
//! crankcase/cooling pair reaches the production roster planner, execution
//! ordering, step pipeline, checkpoint restore, and roster mutation paths
//! through real `Dwelling` assembly and real heat-pump equipment.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hares_core::Dwelling;
use hares_equipment::hvac::heat_pump::{ASHPHeater, HpCooler};
use hares_equipment::{
    CentralAirConditionerConfig, Equipment, EquipmentConfig, HeatPumpCoolerConfig,
    HeatPumpHeaterConfig,
};
use hares_types::{
    BusId, ControlCapabilities, ControlSignal, CoreCapabilities, CoreOutput, EndUse,
    EnvironmentState, EquipmentDescriptor, EquipmentId, ExecutionStage, FuelType, HaresError,
    OperatingMode, PortDeclaration, PortSlots, Telemetry, ZoneId, telemetry_keys as tk,
};

mod common;
#[path = "../../../tests/support/hvac_assembled.rs"]
mod hvac_assembled;

/// The named equipment's published telemetry value for `key`.
fn dwelling_equipment_telemetry(dwelling: &Dwelling, name: &str, key: &str) -> f64 {
    dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == name)
        .unwrap_or_else(|| panic!("the dwelling carries equipment '{name}'"))
        .telemetry()
        .get(key)
        .unwrap_or_else(|| panic!("'{name}' publishes telemetry '{key}'"))
}

/// Applies a per-axis thermostat override so the cooling side calls for
/// cooling while the heating side stays off, independent of the fixture's
/// scheduled setpoints and outdoor temperature.
fn force_cooling_call(
    dwelling: &mut Dwelling,
    cooler: &str,
    heater: &str,
    cooling_c: f64,
    heating_c: f64,
) {
    dwelling
        .apply_control_validated(
            cooler,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(cooling_c),
                deadband_c: None,
            },
            None,
        )
        .unwrap_or_else(|err| panic!("the {cooler} cooling override must be valid: {err}"));
    dwelling
        .apply_control_validated(
            heater,
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(heating_c),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            None,
        )
        .unwrap_or_else(|err| panic!("the {heater} heating override must be valid: {err}"));
}

fn assert_crankcase_follows_cooling_rtf(
    dwelling: &Dwelling,
    heater: &str,
    cooler: &str,
    rated_w: f64,
    context: &str,
) {
    let cooling_rtf = dwelling_equipment_telemetry(dwelling, cooler, tk::RUNTIME_FRACTION);
    let crankcase_w = dwelling_equipment_telemetry(dwelling, heater, tk::CRANKCASE_KW);
    assert!(
        cooling_rtf > 0.0,
        "{context}: the cooler must actually run so the interlock is exercised; rtf={cooling_rtf}"
    );
    let expected = rated_w * (1.0 - cooling_rtf);
    assert!(
        (crankcase_w - expected).abs() < 1e-6,
        "{context}: crankcase draw must be {rated_w} * (1 - cooling_rtf {cooling_rtf}) = {expected}, got {crankcase_w}"
    );
    assert!(
        crankcase_w < rated_w,
        "{context}: cooling runtime must suppress crankcase draw below the full rating"
    );
}

/// A mini-split heat pump HPXML fixture with the same paired heater/cooler
/// shape as the air-source helper.
fn mini_split_heat_pump_hpxml() -> String {
    hvac_assembled::hpxml_with_hvac(&hvac_assembled::hvac(
        r#"<PrimarySystems>
             <PrimaryHeatingSystem idref="HeatPump1"/>
             <PrimaryCoolingSystem idref="HeatPump1"/>
           </PrimarySystems>
           <HeatPump>
             <SystemIdentifier id="HeatPump1"/>
             <HeatPumpType>mini-split</HeatPumpType>
             <HeatPumpFuel>electricity</HeatPumpFuel>
             <HeatingCapacity>18000.0</HeatingCapacity>
             <CoolingCapacity>18000.0</CoolingCapacity>
             <CompressorType>single stage</CompressorType>
             <AnnualHeatingEfficiency><Units>HSPF</Units><Value>9.2</Value></AnnualHeatingEfficiency>
             <AnnualCoolingEfficiency><Units>SEER</Units><Value>16.0</Value></AnnualCoolingEfficiency>
             <SensibleHeatFraction>0.73</SensibleHeatFraction>
           </HeatPump>"#,
        60.0,
        75.0,
    ))
}

/// Default non-overlapping ASHP/MSHP lockouts keep the companion interlock
/// inactive: the cooler is locked out below the crankcase threshold, so the
/// heater draws its full rated crankcase power and the execution order is
/// unaffected.
#[test]
fn default_non_overlapping_ashp_and_mshp_keep_full_crankcase_draw() {
    let (_ashp_dir, mut ashp) = hvac_assembled::build(
        &hvac_assembled::two_stage_air_source_heat_pump(24000.0),
        5.0,
    );
    force_cooling_call(&mut ashp, "ASHP Cooler", "ASHP Heater", 10.0, 5.0);
    ashp.step().expect("the default ASHP dwelling steps");
    assert_eq!(
        dwelling_equipment_telemetry(&ashp, "ASHP Cooler", tk::RUNTIME_FRACTION),
        0.0,
        "the default 10 C cooling lockout keeps the cooler off at 5 C"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&ashp, "ASHP Heater", tk::CRANKCASE_KW),
        50.0,
        "the non-overlapping default ASHP heater draws its full 50 W crankcase power"
    );

    let (_mshp_dir, mut mshp) = hvac_assembled::build(&mini_split_heat_pump_hpxml(), -5.0);
    force_cooling_call(&mut mshp, "MSHP Cooler", "MSHP Heater", 0.0, -10.0);
    mshp.step().expect("the default MSHP dwelling steps");
    assert_eq!(
        dwelling_equipment_telemetry(&mshp, "MSHP Cooler", tk::RUNTIME_FRACTION),
        0.0,
        "the default cooling lockout keeps the MSHP cooler off below its threshold"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&mshp, "MSHP Heater", tk::CRANKCASE_KW),
        15.0,
        "the non-overlapping default MSHP heater draws its full 15 W crankcase power"
    );
}

/// A heating-only HPXML heat pump retains a zero-fraction cooler spec, but
/// that inactive axis cannot overlap the heater's crankcase operation and
/// must not require a compressor pair identity.
#[test]
fn heating_only_heat_pump_ignores_inactive_cooler_during_overlap_planning() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(24000.0).replace(
        "</HeatPump>",
        "<FractionCoolLoadServed>0.0</FractionCoolLoadServed></HeatPump>",
    );
    let overrides = serde_json::json!({"ASHP Cooler": {"min_oat_cooling_c": 0.0}});
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides(&hpxml, 5.0, overrides);
    force_cooling_call(&mut dwelling, "ASHP Cooler", "ASHP Heater", 10.0, 5.0);

    dwelling
        .step()
        .expect("the inactive cooling axis must not reject the heating-only dwelling");
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "ASHP Cooler", tk::RUNTIME_FRACTION),
        0.0,
        "the zero-fraction cooler remains inactive"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "ASHP Heater", tk::CRANKCASE_KW),
        50.0,
        "the heating-only unit keeps its full crankcase draw"
    );
}

/// A cooling-only air-source heat pump has no heating axis to serve, so its
/// inactive heater spec must not demand a backup heating capacity.
#[test]
fn cooling_only_heat_pump_does_not_require_backup_capacity() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(24000.0)
        .replace("<HeatingCapacity>24000.0</HeatingCapacity>", "")
        .replace("<BackupType>integrated</BackupType>", "")
        .replace("<BackupSystemFuel>electricity</BackupSystemFuel>", "")
        .replace(
            "<BackupAnnualHeatingEfficiency><Units>Percent</Units><Value>1.0</Value></BackupAnnualHeatingEfficiency>",
            "",
        )
        .replace("<BackupHeatingCapacity>12000.0</BackupHeatingCapacity>", "")
        .replace(
            "</HeatPump>",
            "<FractionHeatLoadServed>0.0</FractionHeatLoadServed></HeatPump>",
        );
    let (_dir, mut dwelling) = hvac_assembled::build(&hpxml, 5.0);
    force_cooling_call(&mut dwelling, "ASHP Cooler", "ASHP Heater", 10.0, 5.0);

    dwelling
        .step()
        .expect("the cooling-only dwelling steps without backup heat");
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "ASHP Cooler", tk::CRANKCASE_KW),
        50.0,
        "the active cooling side owns the crankcase draw"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "ASHP Heater", tk::CRANKCASE_KW),
        0.0,
        "the inactive heating side draws nothing and needs no backup"
    );
}

/// A custom overlapping ASHP configuration orders the cooler ahead of the
/// heater and forwards the delivered cooling runtime fraction, including a
/// post-PowerLimit reduction, into the heater's crankcase equation.
#[test]
fn overlapping_ashp_forwards_cooling_rtf_and_power_limit_suppression() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(24000.0);
    let overrides = serde_json::json!({"ASHP Cooler": {"min_oat_cooling_c": 0.0}});
    let (_base_dir, mut baseline) =
        hvac_assembled::build_with_overrides(&hpxml, 5.0, overrides.clone());
    force_cooling_call(&mut baseline, "ASHP Cooler", "ASHP Heater", 10.0, 5.0);
    baseline
        .step()
        .expect("the overlapping ASHP dwelling steps");
    assert_crankcase_follows_cooling_rtf(
        &baseline,
        "ASHP Heater",
        "ASHP Cooler",
        50.0,
        "overlapping ASHP",
    );
    let base_rtf = dwelling_equipment_telemetry(&baseline, "ASHP Cooler", tk::RUNTIME_FRACTION);
    let base_crankcase = dwelling_equipment_telemetry(&baseline, "ASHP Heater", tk::CRANKCASE_KW);

    let (_capped_dir, mut capped) = hvac_assembled::build_with_overrides(&hpxml, 5.0, overrides);
    force_cooling_call(&mut capped, "ASHP Cooler", "ASHP Heater", 10.0, 5.0);
    capped
        .apply_control_validated(
            "ASHP Cooler",
            ControlSignal::PowerLimit {
                max_power_w: 500.0,
                ramp_rate_w_per_s: None,
            },
            None,
        )
        .expect("the cooler accepts a power limit");
    capped
        .step()
        .expect("the power-limited overlapping dwelling steps");
    assert_crankcase_follows_cooling_rtf(
        &capped,
        "ASHP Heater",
        "ASHP Cooler",
        50.0,
        "power-limited overlapping ASHP",
    );
    let capped_rtf = dwelling_equipment_telemetry(&capped, "ASHP Cooler", tk::RUNTIME_FRACTION);
    let capped_crankcase = dwelling_equipment_telemetry(&capped, "ASHP Heater", tk::CRANKCASE_KW);
    assert!(
        capped_rtf < base_rtf,
        "the power limit must reduce delivered cooling rtf: base={base_rtf}, capped={capped_rtf}"
    );
    assert!(
        capped_crankcase > base_crankcase,
        "the reduced cooling rtf must leave more crankcase draw: base={base_crankcase}, capped={capped_crankcase}"
    );
}

/// A custom overlapping MSHP configuration suppresses the heater's 15 W
/// crankcase draw by the delivered cooling runtime fraction.
#[test]
fn overlapping_mshp_forwards_cooling_rtf_into_crankcase() {
    let hpxml = mini_split_heat_pump_hpxml();
    let overrides = serde_json::json!({"MSHP Cooler": {"min_oat_cooling_c": -5.0}});
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides(&hpxml, -1.0, overrides);
    force_cooling_call(&mut dwelling, "MSHP Cooler", "MSHP Heater", 5.0, -5.0);
    dwelling
        .step()
        .expect("the overlapping MSHP dwelling steps");
    assert_crankcase_follows_cooling_rtf(
        &dwelling,
        "MSHP Heater",
        "MSHP Cooler",
        15.0,
        "overlapping MSHP",
    );
}

/// The companion runtime fraction is transient per step: after the cooling
/// call ends, the next step's heater returns to its full crankcase draw with
/// no lingering suppression from the prior step.
#[test]
fn companion_rtf_does_not_leak_to_the_next_step() {
    let hpxml = hvac_assembled::two_stage_air_source_heat_pump(24000.0);
    let overrides = serde_json::json!({"ASHP Cooler": {"min_oat_cooling_c": 0.0}});
    let (_dir, mut dwelling) = hvac_assembled::build_with_overrides(&hpxml, 5.0, overrides);
    force_cooling_call(&mut dwelling, "ASHP Cooler", "ASHP Heater", 10.0, 5.0);
    dwelling.step().expect("the suppressed cooling step runs");
    let suppressed = dwelling_equipment_telemetry(&dwelling, "ASHP Heater", tk::CRANKCASE_KW);
    assert!(
        suppressed < 50.0,
        "the cooling step must suppress crankcase draw"
    );

    dwelling
        .apply_control_validated(
            "ASHP Cooler",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(35.0),
                deadband_c: None,
            },
            None,
        )
        .expect("the cooler accepts the off cooling setpoint");
    dwelling.step().expect("the following step runs");
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "ASHP Cooler", tk::RUNTIME_FRACTION),
        0.0,
        "the cooler is off on the following step"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "ASHP Heater", tk::CRANKCASE_KW),
        50.0,
        "the heater must return to its full crankcase draw with no leaked companion rtf"
    );
}

/// A synthetic single-zone dwelling at `outdoor_c` with no assembled HVAC, so
/// the programmatic heat-pump pair tests own every piece of equipment that
/// reaches the roster planner.
fn synthetic_interlock_dwelling(outdoor_c: f64) -> (tempfile::TempDir, Dwelling) {
    let dir = tempfile::tempdir().expect("interlock temp dir");
    let path = dir.path().join("interlock.toml");
    let toml = common::synthetic_dwelling_toml(9100, 3600, None).replace(
        "outdoor_temp_c = 20.0",
        &format!("outdoor_temp_c = {outdoor_c}"),
    );
    std::fs::write(&path, toml).expect("the synthetic interlock TOML writes");
    let dwelling =
        Dwelling::from_toml_config(&path).expect("the synthetic interlock dwelling builds");
    (dir, dwelling)
}

fn programmatic_heater_config(
    name: &str,
    pair_id: Option<&str>,
    threshold_c: f64,
    fraction: Option<f64>,
) -> EquipmentConfig {
    let typed: HeatPumpHeaterConfig = serde_json::from_value(serde_json::json!({
        "zone_id": 1,
        "heating_capacity_w": 8_000.0,
        "heating_eir": 0.33,
        "backup_capacity_w": 0.0,
        "number_of_speeds": 1,
        "fan_power_w": 0.0,
        "compressor_pair_id": pair_id,
        "crankcase_heater_w": 50.0,
        "crankcase_heater_threshold_c": threshold_c,
        "fraction_heating_load_served": fraction,
        "setpoint": {"heating_setpoint_c": 15.0, "cooling_setpoint_c": 30.0},
        "hysteresis_c": 1.0
    }))
    .expect("the programmatic heater typed config deserializes");
    EquipmentConfig::from_typed(name.to_string(), "ASHP Heater".to_string(), typed)
        .expect("the programmatic heater config builds")
}

fn programmatic_cooler_config(
    name: &str,
    pair_id: Option<&str>,
    min_oat_c: f64,
    fraction: Option<f64>,
) -> EquipmentConfig {
    let typed: HeatPumpCoolerConfig = serde_json::from_value(serde_json::json!({
        "zone_id": 1,
        "cooling_capacity_w": 8_000.0,
        "cooling_eir": 0.33,
        "number_of_speeds": 1,
        "fan_power_w": 0.0,
        "min_oat_cooling_c": min_oat_c,
        "compressor_pair_id": pair_id,
        "fraction_cooling_load_served": fraction,
        "setpoint": {"heating_setpoint_c": 15.0, "cooling_setpoint_c": 30.0},
        "hysteresis_c": 1.0
    }))
    .expect("the programmatic cooler typed config deserializes");
    EquipmentConfig::from_typed(name.to_string(), "ASHP Cooler".to_string(), typed)
        .expect("the programmatic cooler config builds")
}

fn try_add_programmatic_heater(
    dwelling: &mut Dwelling,
    config: EquipmentConfig,
) -> Result<(), HaresError> {
    let env = dwelling.latest_env().clone();
    let mut eq = ASHPHeater::new(config.clone());
    eq.init(&config, &env)
        .expect("the programmatic heater initializes");
    dwelling.add_equipment(Box::new(eq))
}

/// Arms a real heater's companion input through production stepping: the
/// real cooler delivers, then an unrelated unit fails validation between the
/// cooler and heater, aborting the step before the heater consumes the input.
/// Removing only the blocker leaves the pair and that reachable transient in
/// place for the failure-path assertions.
fn dwelling_with_companion_armed_by_aborted_step(
    heater_name: &str,
    cooler_name: &str,
    pair_id: &str,
) -> (tempfile::TempDir, Dwelling) {
    let (dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_cooler(
        &mut dwelling,
        programmatic_cooler_config(cooler_name, Some(pair_id), 0.0, None),
    )
    .expect("the real cooler joins before its partner");
    let mut blocker = FailingThermalEquipment::new(
        "Validation Blocker",
        ZoneId(1),
        None,
        ThermalEquipmentFailure::Validation,
    );
    blocker
        .init(&EquipmentConfig::default(), dwelling.latest_env())
        .expect("the validation blocker initializes");
    dwelling
        .add_equipment(Box::new(blocker))
        .expect("the validation blocker joins between cooler and heater");
    try_add_programmatic_heater(
        &mut dwelling,
        programmatic_heater_config(heater_name, Some(pair_id), 10.0, None),
    )
    .expect("the real heater joins after the validation blocker");
    force_cooling_call(&mut dwelling, cooler_name, heater_name, 0.0, 0.0);

    let err = dwelling
        .step()
        .expect_err("the blocker aborts the step after the real cooler delivers");
    assert!(
        err.to_string().contains("port/core electrical consistency"),
        "the intended mid-step validation abort must run: {err}"
    );
    assert!(
        dwelling_equipment_telemetry(&dwelling, cooler_name, tk::RUNTIME_FRACTION) > 0.0,
        "the real cooler must deliver before the abort to arm the heater"
    );
    dwelling
        .remove_equipment("Validation Blocker")
        .expect("the validation blocker leaves after the aborted step");
    (dir, dwelling)
}

fn try_add_programmatic_cooler(
    dwelling: &mut Dwelling,
    config: EquipmentConfig,
) -> Result<(), HaresError> {
    let env = dwelling.latest_env().clone();
    let mut eq = HpCooler::ashp_cooler(config.clone());
    eq.init(&config, &env)
        .expect("the programmatic cooler initializes");
    dwelling.add_equipment(Box::new(eq))
}

/// Missing `compressor_pair_id` on either or both sides of an overlapping
/// programmatic pair fails closed at roster planning.
#[test]
fn overlapping_programmatic_pair_without_identity_fails_closed() {
    for (heater_id, cooler_id) in [
        (None, None),
        (None, Some("cooler-only")),
        (Some("heater-only"), None),
    ] {
        let (_dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
        try_add_programmatic_heater(
            &mut dwelling,
            programmatic_heater_config("Paired Heater", heater_id, 10.0, None),
        )
        .expect("the solo heater joins before its partner");
        let err = try_add_programmatic_cooler(
            &mut dwelling,
            programmatic_cooler_config("Paired Cooler", cooler_id, 0.0, None),
        )
        .expect_err("an overlapping pair missing an identity must fail closed");
        let message = err.to_string();
        assert!(
            message.contains("compressor_pair_id")
                && message.contains("Paired Heater")
                && message.contains("Paired Cooler"),
            "the fail-closed error must name the missing identity and both units: {message}"
        );
    }
}

/// Matching explicit identifiers enable the programmatic interlock; distinct
/// identifiers co-located in the same zone stay independent half-pairs with
/// zero cross-pair suppression.
#[test]
fn programmatic_pair_identity_controls_interlock_and_never_cross_wires() {
    let (_paired_dir, mut paired) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_heater(
        &mut paired,
        programmatic_heater_config("Paired Heater", Some("shared-pair"), 10.0, None),
    )
    .expect("the identified heater joins");
    try_add_programmatic_cooler(
        &mut paired,
        programmatic_cooler_config("Paired Cooler", Some("shared-pair"), 0.0, None),
    )
    .expect("the matching identified cooler joins");
    force_cooling_call(&mut paired, "Paired Cooler", "Paired Heater", 0.0, 0.0);
    paired.step().expect("the matching programmatic pair steps");
    assert_crankcase_follows_cooling_rtf(
        &paired,
        "Paired Heater",
        "Paired Cooler",
        50.0,
        "matching programmatic pair",
    );

    let (_separate_dir, mut separate) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_heater(
        &mut separate,
        programmatic_heater_config("Half Heater", Some("heater-pair"), 10.0, None),
    )
    .expect("the separated heater joins");
    try_add_programmatic_cooler(
        &mut separate,
        programmatic_cooler_config("Half Cooler", Some("cooler-pair"), 0.0, None),
    )
    .expect("the separated cooler joins");
    force_cooling_call(&mut separate, "Half Cooler", "Half Heater", 0.0, 0.0);
    separate.step().expect("the separated half-pairs step");
    let cooler_rtf = dwelling_equipment_telemetry(&separate, "Half Cooler", tk::RUNTIME_FRACTION);
    assert!(
        cooler_rtf > 0.0,
        "the separated cooler must run to prove there is no cross-pair suppression"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&separate, "Half Heater", tk::CRANKCASE_KW),
        50.0,
        "a distinct pair id must never let another cooler suppress this heater"
    );
}

/// Duplicate non-empty identifiers on two heaters or two coolers fail closed
/// at roster planning naming the duplicate identifier.
#[test]
fn duplicate_programmatic_pair_ids_fail_closed() {
    let (_heater_dir, mut heater_dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_heater(
        &mut heater_dwelling,
        programmatic_heater_config("Heater A", Some("dup-heater"), 10.0, None),
    )
    .expect("the first heater joins");
    let err = try_add_programmatic_heater(
        &mut heater_dwelling,
        programmatic_heater_config("Heater B", Some("dup-heater"), 10.0, None),
    )
    .expect_err("two heaters sharing one pair id must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("dup-heater") && message.contains("heater"),
        "the duplicate heater error must name the duplicate id and axis: {message}"
    );

    let (_cooler_dir, mut cooler_dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_cooler(
        &mut cooler_dwelling,
        programmatic_cooler_config("Cooler A", Some("dup-cooler"), 0.0, None),
    )
    .expect("the first cooler joins");
    let err = try_add_programmatic_cooler(
        &mut cooler_dwelling,
        programmatic_cooler_config("Cooler B", Some("dup-cooler"), 0.0, None),
    )
    .expect_err("two coolers sharing one pair id must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("dup-cooler") && message.contains("cooler"),
        "the duplicate cooler error must name the duplicate id and axis: {message}"
    );
}

/// Non-overlapping programmatic defaults with missing identities remain
/// accepted, including beside a standalone air conditioner whose safe
/// `cooling_min_oat_c() == None` keeps it out of the heat-pump pairing.
#[test]
fn non_overlapping_programmatic_defaults_without_identity_are_accepted() {
    let (_dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_heater(
        &mut dwelling,
        programmatic_heater_config("Default Heater", None, 10.0, None),
    )
    .expect("the non-overlapping default heater joins");
    try_add_programmatic_cooler(
        &mut dwelling,
        programmatic_cooler_config("Default Cooler", None, 10.0, Some(0.4)),
    )
    .expect("the non-overlapping default cooler joins beside its heater");

    let standalone_config: CentralAirConditionerConfig =
        serde_json::from_value(serde_json::json!({
            "zone_id": 1,
            "capacity_w": 8_000.0,
            "eir": 0.33,
            "number_of_speeds": 1,
            "fan_power_w": 0.0,
            "fraction_load_served": 0.4,
            "setpoint": {"heating_setpoint_c": 15.0, "cooling_setpoint_c": 30.0}
        }))
        .expect("the standalone air-conditioner config deserializes");
    let config = EquipmentConfig::from_typed(
        "Standalone AC".to_string(),
        "Air Conditioner".to_string(),
        standalone_config,
    )
    .expect("the standalone air-conditioner config builds");
    let env = dwelling.latest_env().clone();
    let mut ac = hares_equipment::hvac::air_conditioner::AirConditioner::new(config.clone());
    ac.init(&config, &env)
        .expect("the standalone AC initializes");
    dwelling
        .add_equipment(Box::new(ac))
        .expect("the standalone AC joins without affecting the heat-pump pairing");
}

/// Mid-run roster mutations rebuild the dense pairing without stale indices:
/// removing one side leaves a safe half-pair, re-adding it on the other side
/// of its partner restores the link at changed indices, and replacing the
/// heater preserves the pair by explicit identity.
#[test]
fn roster_mutations_rebuild_the_companion_pairing_without_stale_indices() {
    let (_dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_heater(
        &mut dwelling,
        programmatic_heater_config("Mutable Heater", Some("mutable-pair"), 10.0, None),
    )
    .expect("the mutable heater joins");
    try_add_programmatic_cooler(
        &mut dwelling,
        programmatic_cooler_config("Mutable Cooler", Some("mutable-pair"), 0.0, None),
    )
    .expect("the mutable cooler joins");
    force_cooling_call(&mut dwelling, "Mutable Cooler", "Mutable Heater", 0.0, 0.0);
    dwelling.step().expect("the paired step runs");
    assert_crankcase_follows_cooling_rtf(
        &dwelling,
        "Mutable Heater",
        "Mutable Cooler",
        50.0,
        "before the roster mutation",
    );

    let removed_heater = dwelling
        .remove_equipment("Mutable Heater")
        .expect("removing the heater leaves a safe half-pair");
    dwelling.step().expect("the half-pair dwelling steps");
    assert!(
        dwelling_equipment_telemetry(&dwelling, "Mutable Cooler", tk::RUNTIME_FRACTION) > 0.0,
        "the surviving cooler still runs as a safe half-pair"
    );

    dwelling
        .add_equipment(removed_heater)
        .expect("re-adding the heater after the cooler restores the pair at new indices");
    force_cooling_call(&mut dwelling, "Mutable Cooler", "Mutable Heater", 0.0, 0.0);
    dwelling.step().expect("the restored pair steps");
    assert_crankcase_follows_cooling_rtf(
        &dwelling,
        "Mutable Heater",
        "Mutable Cooler",
        50.0,
        "after re-adding the heater at a changed index",
    );

    let config = programmatic_heater_config("Replacement Heater", Some("mutable-pair"), 10.0, None);
    let env = dwelling.latest_env().clone();
    let mut replacement_heater = ASHPHeater::new(config.clone());
    replacement_heater
        .init(&config, &env)
        .expect("the replacement heater initializes");
    let _replaced = dwelling
        .replace_equipment("Mutable Heater", Box::new(replacement_heater))
        .expect("replacing the heater preserves the explicit pair");
    force_cooling_call(
        &mut dwelling,
        "Mutable Cooler",
        "Replacement Heater",
        0.0,
        0.0,
    );
    dwelling.step().expect("the replaced pair steps");
    let cooler_rtf =
        dwelling_equipment_telemetry(&dwelling, "Mutable Cooler", tk::RUNTIME_FRACTION);
    let crankcase = dwelling_equipment_telemetry(&dwelling, "Replacement Heater", tk::CRANKCASE_KW);
    assert!(
        cooler_rtf > 0.0 && (crankcase - 50.0 * (1.0 - cooler_rtf)).abs() < 1e-6,
        "the replacement heater must link to the surviving cooler: rtf={cooler_rtf}, crankcase={crankcase}"
    );
}

#[derive(Clone, Copy)]
enum ThermalEquipmentFailure {
    Step,
    Validation,
}

/// A thermal-equipment double that fails either its step or post-step
/// electrical validation, optionally exposing a heat-pump companion identity.
struct FailingThermalEquipment {
    descriptor: EquipmentDescriptor,
    telemetry: Telemetry,
    core_output: CoreOutput,
    pair_id: Option<String>,
    failure: ThermalEquipmentFailure,
    crankcase_threshold_c: Option<f64>,
    companion_rtf: Arc<AtomicU64>,
}

impl FailingThermalEquipment {
    fn new(
        name: &str,
        zone: ZoneId,
        pair_id: Option<&str>,
        failure: ThermalEquipmentFailure,
    ) -> Self {
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(0),
                name: name.to_string(),
                end_use: EndUse::HVAC_COOLING,
                equipment_type: Cow::Borrowed("FailingThermalEquipment"),
                zone: Some(zone),
                fuel: FuelType::Electric,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::empty(),
                core_capabilities: CoreCapabilities::empty(),
                telemetry_fields: Vec::new(),
                zone_type: None,
            },
            telemetry: Telemetry::default(),
            core_output: CoreOutput::default(),
            pair_id: pair_id.map(str::to_string),
            failure,
            crankcase_threshold_c: None,
            companion_rtf: Arc::new(AtomicU64::new(0.0f64.to_bits())),
        }
    }

    fn tracking_heater(
        name: &str,
        zone: ZoneId,
        pair_id: Option<&str>,
        threshold_c: f64,
    ) -> (Self, Arc<AtomicU64>) {
        let mut heater = Self::new(name, zone, pair_id, ThermalEquipmentFailure::Step);
        heater.descriptor.end_use = EndUse::HVAC_HEATING;
        heater.crankcase_threshold_c = Some(threshold_c);
        let companion_rtf = Arc::clone(&heater.companion_rtf);
        (heater, companion_rtf)
    }
}

fn companion_value(rtf: &Arc<AtomicU64>) -> f64 {
    f64::from_bits(rtf.load(Ordering::Relaxed))
}

impl Equipment for FailingThermalEquipment {
    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn ports(&self) -> &[PortDeclaration] {
        &[]
    }

    fn init(
        &mut self,
        _config: &EquipmentConfig,
        _env: &EnvironmentState,
    ) -> Result<(), HaresError> {
        Ok(())
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        OperatingMode::Cooling
    }

    fn step(
        &mut self,
        _env: &EnvironmentState,
        _dt: std::time::Duration,
        ports: &mut PortSlots,
    ) -> Result<(), HaresError> {
        ports.accumulate(&hares_types::PortContribution::Electrical {
            active_power_w: 1_500.0,
            reactive_power_var: 0.0,
            bus_id: BusId::MAIN,
            switchover_unserved_w: 0.0,
        })?;
        match self.failure {
            ThermalEquipmentFailure::Step => Err(HaresError::Equipment(
                "simulated thermal equipment step failure".to_string(),
            )),
            // The default core output reports no electric flow, contradicting
            // the port contribution above after the step itself succeeds.
            ThermalEquipmentFailure::Validation => Ok(()),
        }
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        Ok(Vec::new())
    }

    fn load_state(&mut self, _state: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> Result<(), HaresError> {
        hares_equipment::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn apply_signal(&mut self, _signal: &ControlSignal) -> Result<(), HaresError> {
        Ok(())
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        Vec::new()
    }

    fn compressor_pair_id(&self) -> Option<&str> {
        self.pair_id.as_deref()
    }

    fn cooling_min_oat_c(&self) -> Option<f64> {
        (self.descriptor.end_use == EndUse::HVAC_COOLING)
            .then_some(0.0)
            .filter(|_| self.pair_id.is_some())
    }

    fn crankcase_threshold_c(&self) -> Option<f64> {
        self.crankcase_threshold_c
    }

    fn set_companion_compressor_rtf(&mut self, rtf: f64) {
        self.companion_rtf.store(rtf.to_bits(), Ordering::Relaxed);
    }
}

/// A target dwelling with the same programmatic pair identities in a changed
/// positional order: checkpoint restore keeps the target's rebuilt pairing
/// and resets transient cooling/companion state cleanly.
#[test]
fn checkpoint_restore_preserves_the_overlapping_pairing() {
    let build = || {
        let (dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
        try_add_programmatic_heater(
            &mut dwelling,
            programmatic_heater_config("Checkpoint Heater", Some("checkpoint-pair"), 10.0, None),
        )
        .expect("the checkpoint heater joins");
        try_add_programmatic_cooler(
            &mut dwelling,
            programmatic_cooler_config("Checkpoint Cooler", Some("checkpoint-pair"), 0.0, None),
        )
        .expect("the checkpoint cooler joins");
        (dir, dwelling)
    };

    let (_source_dir, mut source) = build();
    force_cooling_call(
        &mut source,
        "Checkpoint Cooler",
        "Checkpoint Heater",
        0.0,
        0.0,
    );
    source.step().expect("the source step runs");
    assert_crankcase_follows_cooling_rtf(
        &source,
        "Checkpoint Heater",
        "Checkpoint Cooler",
        50.0,
        "source before checkpoint",
    );
    let checkpoint = source.save_checkpoint().expect("the checkpoint saves");

    let (_restored_dir, mut restored) = build();
    let moved_heater = restored
        .remove_equipment("Checkpoint Heater")
        .expect("the target heater leaves for a positional roster change");
    restored
        .add_equipment(moved_heater)
        .expect("the target heater rejoins after its cooler");
    restored
        .load_checkpoint(checkpoint)
        .expect("the checkpoint restores into the same roster");
    force_cooling_call(
        &mut restored,
        "Checkpoint Cooler",
        "Checkpoint Heater",
        0.0,
        0.0,
    );

    force_cooling_call(
        &mut source,
        "Checkpoint Cooler",
        "Checkpoint Heater",
        0.0,
        0.0,
    );
    source.step().expect("the continuous tail step runs");
    restored.step().expect("the restored tail step runs");

    let source_rtf =
        dwelling_equipment_telemetry(&source, "Checkpoint Cooler", tk::RUNTIME_FRACTION);
    let restored_rtf =
        dwelling_equipment_telemetry(&restored, "Checkpoint Cooler", tk::RUNTIME_FRACTION);
    let source_crankcase =
        dwelling_equipment_telemetry(&source, "Checkpoint Heater", tk::CRANKCASE_KW);
    let restored_crankcase =
        dwelling_equipment_telemetry(&restored, "Checkpoint Heater", tk::CRANKCASE_KW);
    assert_eq!(
        restored_rtf.to_bits(),
        source_rtf.to_bits(),
        "the restored cooler matches the continuous cooler bitwise"
    );
    assert_eq!(
        restored_crankcase.to_bits(),
        source_crankcase.to_bits(),
        "the restored companion interlock matches the continuous run bitwise"
    );
    assert_crankcase_follows_cooling_rtf(
        &restored,
        "Checkpoint Heater",
        "Checkpoint Cooler",
        50.0,
        "restored overlapping pair",
    );
}

/// Removing a cooler after an aborted step leaves a safe half-pair: the
/// surviving heater must not consume the companion input armed before the
/// abort now that no cooler remains to refresh it.
#[test]
fn removing_cooler_after_aborted_step_clears_companion_before_half_pair_step() {
    let (_dir, mut dwelling) = dwelling_with_companion_armed_by_aborted_step(
        "Half Pair Heater",
        "Removed Cooler",
        "half-pair-abort",
    );
    dwelling
        .remove_equipment("Removed Cooler")
        .expect("the cooler leaves its heater as a half-pair");

    dwelling
        .step()
        .expect("the surviving heater steps as a safe half-pair");

    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "Half Pair Heater", tk::CRANKCASE_KW),
        50.0,
        "removing the cooler must clear the aborted step's armed companion input"
    );
}

/// A rolled-back cooler step forwards `0.0` to its paired heater, so the
/// heater keeps its full crankcase draw instead of using the failed cooler's
/// stale runtime fraction.
#[test]
fn failed_cooler_step_forwards_zero_rtf_to_paired_heater() {
    let (_dir, mut dwelling) = dwelling_with_companion_armed_by_aborted_step(
        "Failure Heater",
        "Failure Cooler",
        "fail-pair",
    );
    let mut cooler = FailingThermalEquipment::new(
        "Failure Cooler",
        ZoneId(1),
        Some("fail-pair"),
        ThermalEquipmentFailure::Step,
    );
    cooler
        .init(&EquipmentConfig::default(), dwelling.latest_env())
        .expect("the failing cooler initializes");
    dwelling
        .replace_equipment("Failure Cooler", Box::new(cooler))
        .expect("the failing cooler replaces its real counterpart in the armed pair");
    dwelling
        .step()
        .expect("the recoverable cooler failure lets the step complete");
    assert!(
        dwelling.health().port_rollbacks >= 1,
        "the failing cooler step must exercise the rollback path"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "Failure Heater", tk::CRANKCASE_KW),
        50.0,
        "a failed/rolled-back cooler must forward 0.0 rtf, leaving full crankcase draw"
    );
}

/// A post-step validation failure clears the companion input armed by the
/// real cooler's preceding delivery, before the aborted step can leave it for
/// a later step.
#[test]
fn validation_failed_cooler_clears_armed_companion_input() {
    let (_dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_cooler(
        &mut dwelling,
        programmatic_cooler_config("Validation Cooler", Some("validation-pair"), 0.0, None),
    )
    .expect("the real cooler joins");
    let mut blocker = FailingThermalEquipment::new(
        "Validation Blocker",
        ZoneId(1),
        None,
        ThermalEquipmentFailure::Validation,
    );
    blocker
        .init(&EquipmentConfig::default(), dwelling.latest_env())
        .expect("the validation blocker initializes");
    dwelling
        .add_equipment(Box::new(blocker))
        .expect("the validation blocker joins between cooler and heater");
    let (mut heater, companion_rtf) = FailingThermalEquipment::tracking_heater(
        "Validation Heater",
        ZoneId(1),
        Some("validation-pair"),
        10.0,
    );
    heater
        .init(&EquipmentConfig::default(), dwelling.latest_env())
        .expect("the tracking heater initializes");
    dwelling
        .add_equipment(Box::new(heater))
        .expect("the tracking heater joins after the blocker");
    dwelling
        .apply_control_validated(
            "Validation Cooler",
            ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(0.0),
                deadband_c: None,
            },
            None,
        )
        .expect("the real cooler accepts the cooling override");

    let err = dwelling
        .step()
        .expect_err("the blocker aborts the step after the real cooler delivers");
    assert!(
        err.to_string().contains("port/core electrical consistency"),
        "the intended arming abort must run: {err}"
    );
    assert!(
        companion_value(&companion_rtf) > 0.0,
        "the real cooler must arm the heater through the production forwarding path"
    );
    dwelling
        .remove_equipment("Validation Blocker")
        .expect("the arming blocker leaves while the pair survives");
    let mut cooler = FailingThermalEquipment::new(
        "Validation Cooler",
        ZoneId(1),
        Some("validation-pair"),
        ThermalEquipmentFailure::Validation,
    );
    cooler
        .init(&EquipmentConfig::default(), dwelling.latest_env())
        .expect("the invalid cooler initializes");
    dwelling
        .replace_equipment("Validation Cooler", Box::new(cooler))
        .expect("the invalid cooler replaces its real counterpart in the armed pair");
    assert!(
        companion_value(&companion_rtf) > 0.0,
        "the fixture must still hold the armed input before validation fails"
    );

    let err = dwelling
        .step()
        .expect_err("the cooler's port/core contradiction fails validation");
    assert!(
        err.to_string().contains("port/core electrical consistency"),
        "the intended validation path must run: {err}"
    );
    assert_eq!(
        companion_value(&companion_rtf),
        0.0,
        "validation rollback must clear the armed companion input immediately"
    );
}

/// Two overlapping pairs on the same zone route cooler_a -> heater_a and
/// cooler_b -> heater_b independently under the sequential-allocation plan:
/// an off cooler_a does not suppress heater_a with cooler_b's runtime, and
/// heater_b follows only cooler_b.
#[test]
fn same_zone_pairs_route_independently_under_the_sequential_plan() {
    let (_dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
    for (heater_name, pair_id) in [("Heater A", "pair-a"), ("Heater B", "pair-b")] {
        try_add_programmatic_heater(
            &mut dwelling,
            programmatic_heater_config(heater_name, Some(pair_id), 10.0, Some(0.5)),
        )
        .expect("the multi-system heater joins");
    }
    for (cooler_name, pair_id) in [("Cooler A", "pair-a"), ("Cooler B", "pair-b")] {
        try_add_programmatic_cooler(
            &mut dwelling,
            programmatic_cooler_config(cooler_name, Some(pair_id), 0.0, Some(0.5)),
        )
        .expect("the multi-system cooler joins");
    }
    for (cooler_name, heater_name) in [("Cooler A", "Heater A"), ("Cooler B", "Heater B")] {
        force_cooling_call(&mut dwelling, cooler_name, heater_name, 0.0, 0.0);
    }
    dwelling
        .apply_control_validated(
            "Cooler A",
            ControlSignal::ModeOverride {
                mode: OperatingMode::Off,
            },
            None,
        )
        .expect("Cooler A accepts the off override");

    dwelling
        .step()
        .expect("the multi-system same-zone sequential step runs");

    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "Cooler A", tk::RUNTIME_FRACTION),
        0.0,
        "the forced-off Cooler A must not run"
    );
    let cooler_b_rtf = dwelling_equipment_telemetry(&dwelling, "Cooler B", tk::RUNTIME_FRACTION);
    assert!(
        cooler_b_rtf > 0.0,
        "Cooler B must run in the sequential cooling group"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "Heater A", tk::CRANKCASE_KW),
        50.0,
        "Cooler B must never suppress the independently paired Heater A"
    );
    let heater_b_crankcase = dwelling_equipment_telemetry(&dwelling, "Heater B", tk::CRANKCASE_KW);
    let expected = 50.0 * (1.0 - cooler_b_rtf);
    assert!(
        (heater_b_crankcase - expected).abs() < 1e-6,
        "Heater B must follow only Cooler B's delivered rtf: expected {expected}, got {heater_b_crankcase}"
    );
}

/// A portable resistance heater joins a roster carrying an overlapping
/// crankcase/cooling pair without joining the pair, the sequential-allocation
/// membership, or the companion interlock: its own draw stays under Plug
/// Loads while the paired crankcase still follows the cooler's runtime.
#[test]
fn portable_heater_does_not_join_an_overlapping_companion_pair() {
    let (_dir, mut dwelling) = synthetic_interlock_dwelling(5.0);
    try_add_programmatic_heater(
        &mut dwelling,
        programmatic_heater_config("Paired Heater", Some("pair-portable"), 10.0, Some(0.5)),
    )
    .expect("the paired heater joins");
    try_add_programmatic_cooler(
        &mut dwelling,
        programmatic_cooler_config("Paired Cooler", Some("pair-portable"), 0.0, Some(0.5)),
    )
    .expect("the paired cooler joins");

    let mut spec =
        common::sample_equipment_spec("Portable Heater", "Portable Heater", serde_json::json!({}));
    spec.parameters
        .insert("initial_on".into(), serde_json::json!(true));
    spec.parameters
        .insert("rated_power_w".into(), serde_json::json!(1500.0));
    dwelling
        .add_equipment_spec(spec)
        .expect("the portable heater joins the paired roster");

    let portable = dwelling
        .equipment()
        .iter()
        .find(|eq| eq.descriptor().name == "Portable Heater")
        .expect("portable heater is live");
    assert!(portable.hvac_load_fraction().is_none());
    assert!(portable.compressor_pair_id().is_none());
    assert!(portable.cooling_min_oat_c().is_none());
    assert!(portable.crankcase_threshold_c().is_none());
    assert_eq!(portable.descriptor().end_use, EndUse::PLUG_LOADS);

    force_cooling_call(&mut dwelling, "Paired Cooler", "Paired Heater", 0.0, 0.0);
    dwelling
        .step()
        .expect("the paired roster with a portable heater steps");

    let cooler_rtf = dwelling_equipment_telemetry(&dwelling, "Paired Cooler", tk::RUNTIME_FRACTION);
    assert!(
        cooler_rtf > 0.0,
        "the paired cooler still runs with the portable heater on the roster"
    );
    let crankcase = dwelling_equipment_telemetry(&dwelling, "Paired Heater", tk::CRANKCASE_KW);
    let expected = 50.0 * (1.0 - cooler_rtf);
    assert!(
        (crankcase - expected).abs() < 1e-6,
        "the paired crankcase still follows only its cooler: expected {expected}, got {crankcase}"
    );
    assert_eq!(
        dwelling_equipment_telemetry(&dwelling, "Portable Heater", tk::ELECTRIC_KW),
        1500.0,
        "the portable heater still draws its rated element alongside the pair"
    );
}
