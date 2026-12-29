//! Composition-time resolution of programmatic DX equipment specs.
//!
//! These tests exercise [`resolve_dx_spec_with_defaults`] through the real
//! shipped defaults store, verifying that a programmatic or Python DX spec
//! shares the HPXML resolver's rating lookup, curve selection, and typed
//! config construction.

use std::path::Path;

use hares_equipment::hvac::cooling_config::{CentralAirConditionerConfig, RoomAcConfig};
use hares_equipment::hvac::heating_config::{ElectricBoilerConfig, ElectricFurnaceConfig};
use hares_input::{
    DefaultsStore, EquipmentSpec,
    hpxml::{
        build_typed_spec,
        resolve_hvac::{DuctDseParams, rebuild_hvac_typed_config},
    },
    resolve_dx_spec_with_defaults,
};
use hares_types::FuelType;
use serde_json::{Map, Value, json};

fn defaults_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python/hares/defaults")
}

fn repo_defaults() -> DefaultsStore {
    DefaultsStore::load(&defaults_dir()).expect("load defaults")
}

fn dx_spec(name: &str, parameters: Map<String, Value>) -> EquipmentSpec {
    EquipmentSpec {
        distribution_system_idref: None,
        name: name.to_string(),
        instance_name: Some(name.to_string()),
        fuel_type: FuelType::Electric,
        parameters,
        typed_overrides: Map::new(),
        zip_params: None,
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

fn typed<T: hares_equipment::EquipmentTypedConfig>(spec: &EquipmentSpec) -> T {
    spec.typed_config
        .as_ref()
        .expect("the spec carries a typed config")
        .typed()
        .expect("the typed config deserializes")
}

/// A two-speed central AC with only a rated SEER resolves its stage table,
/// curves, and typed config from the shipped defaults.
#[test]
fn two_speed_ac_resolves_stage_table_and_typed_curves() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the two-speed AC resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.number_of_speeds, 2);
    assert_eq!(
        cfg.stage_capacities_w.as_ref().map(Vec::len),
        Some(2),
        "the resolved stage capacity ladder reaches the typed config"
    );
    let curves = cfg.curves.expect("the typed AC carries a curve set");
    assert_eq!(curves.stages.len(), 2);
    assert!(
        curves
            .stages
            .iter()
            .all(|stage| stage.capacity_ft.is_some()),
        "every resolved stage carries a capacity curve"
    );
}

/// A single-speed Room AC resolves the narrow temperature-only curve set from
/// its shipped `Single_1` row: no flow-fraction, part-load, or bounds fields.
#[test]
fn room_ac_single_speed_emits_temperature_only_curves() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
    params.insert("efficiency_eer".to_string(), json!(11.0));
    let mut spec = dx_spec("Room AC", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the single-speed Room AC resolves");

    let cfg: RoomAcConfig = typed(&spec);
    let curves = cfg.curves.expect("the typed Room AC carries a curve set");
    assert_eq!(curves.stages.len(), 1);
    let stage = &curves.stages[0];
    assert!(stage.capacity_ft.is_some(), "capacity_ft is emitted");
    assert!(stage.eir_ft.is_some(), "eir_ft is emitted");
    assert!(stage.capacity_ff.is_none(), "flow curves stay absent");
    assert!(stage.eir_ff.is_none(), "flow curves stay absent");
    assert!(stage.plf_fplr.is_none(), "the PLF curve stays absent");
    assert!(curves.bounds.is_none(), "no bounds are pinned");
}

/// With neither a control mode nor a speed count declared, the stage count
/// infers from the rated cooling efficiency's SEER threshold.
#[test]
fn speed_count_infers_from_the_rating_when_undeclared() {
    let defaults = repo_defaults();
    for (seer, expected) in [(16.0, 2_u64), (22.0, 4)] {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("efficiency_seer".to_string(), json!(seer));
        let mut spec = dx_spec("Air Conditioner", params);

        resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .unwrap_or_else(|err| panic!("SEER {seer} resolves: {err}"));

        assert_eq!(
            spec.parameters.get("number_of_speeds"),
            Some(&json!(expected)),
            "SEER {seer} infers {expected} speeds"
        );
    }
}

/// A mini-split with neither a control mode nor a speed count declared keeps
/// the four-speed variable-speed model.
#[test]
fn mshp_defaults_to_four_speeds_when_undeclared() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    let mut spec = dx_spec("MSHP Cooler", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("an undeclared mini-split cooler resolves");

    assert_eq!(
        spec.parameters.get("number_of_speeds"),
        Some(&json!(4)),
        "the mini-split four-speed default applies"
    );
}

/// A caller-declared curve set is authoritative and reaches the typed config
/// unchanged rather than being replaced by the rating's default family.
#[test]
fn caller_declared_curves_are_preserved() {
    let defaults = repo_defaults();
    let declared = json!({
        "stages": [{
            "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        }]
    });
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(1));
    params.insert("curves".to_string(), declared.clone());
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the caller-curve AC resolves");

    assert_eq!(
        spec.parameters.get("curves"),
        Some(&declared),
        "the caller's curve set is not replaced"
    );
    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.curves.expect("typed curves").stages.len(), 1);
}

/// An explicit measured stage table is preserved and bypasses rating-based
/// stage fabrication; an omitted scalar capacity derives from the final stage.
#[test]
fn explicit_stage_table_is_preserved_and_scalar_derives() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w_stage_0".to_string(), json!(8_000.0));
    params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
    params.insert("cooling_eir_stage_0".to_string(), json!(0.25));
    params.insert("cooling_eir_stage_1".to_string(), json!(0.30));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the explicit-table AC resolves");

    assert_eq!(
        spec.parameters.get("cooling_capacity_w_stage_0"),
        Some(&json!(8_000.0)),
        "the measured table is preserved"
    );
    assert!(
        spec.parameters
            .get("cooling_capacity_ratio_stage_0")
            .is_none(),
        "no rating-based stage ratios are fabricated"
    );
    assert_eq!(
        spec.parameters.get("cooling_capacity_w"),
        Some(&json!(24_000.0)),
        "the omitted scalar capacity derives from the final stage"
    );
    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(
        cfg.eir, 0.30,
        "the omitted scalar EIR derives from the final measured stage"
    );
}

/// An autosized spec that also declares an absolute stage-capacity table is
/// refused: an autosized capacity has no scaling reference for absolute stages.
#[test]
fn autosize_with_absolute_stage_capacities_is_refused() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("autosize_cooling".to_string(), json!(true));
    params.insert("cooling_capacity_w_stage_0".to_string(), json!(8_000.0));
    params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("autosize plus absolute stages must fail closed");
    assert!(
        err.to_string().contains("autosize is true"),
        "the error names the conflict: {err}"
    );
}

/// A fixed-speed `CSPF` rating acquires the ISO 16358-1 cycling coefficient
/// and never a conflicting part-load curve.
#[test]
fn fixed_speed_cspf_sets_the_iso_cycling_coefficient() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
    params.insert("number_of_speeds".to_string(), json!(1));
    params.insert("rating".to_string(), json!({"kind": "CSPF", "value": 5.0}));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the fixed-speed CSPF AC resolves");

    assert_eq!(spec.parameters.get("plf_cd"), Some(&json!(0.25)));
    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.plf_cd, Some(0.25));
    if let Some(curves) = &cfg.curves {
        assert!(
            curves.stages.iter().all(|stage| stage.plf_fplr.is_none()),
            "a fixed-speed CSPF unit carries no plf_fplr beside plf_cd"
        );
    }
}

/// A fixed-speed `CSPF` unit that declares a cycling coefficient other than
/// the ISO value is refused rather than silently overwriting it.
#[test]
fn fixed_speed_cspf_rejects_a_non_iso_cycling_coefficient() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
    params.insert("number_of_speeds".to_string(), json!(1));
    params.insert("rating".to_string(), json!({"kind": "CSPF", "value": 5.0}));
    params.insert("plf_cd".to_string(), json!(0.10));
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("a non-ISO plf_cd must fail closed");
    assert!(
        err.to_string().contains("plf_cd"),
        "the error names the cycling coefficient: {err}"
    );
}

/// A four-speed mini-split cooler rated in `CSPF` resolves its stage table
/// through the scoped ductless variable-speed bridge rather than failing.
#[test]
fn four_speed_mshp_cooler_cspf_resolves_through_the_bridge() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("number_of_speeds".to_string(), json!(4));
    params.insert("speed_control_mode".to_string(), json!("variable_speed"));
    params.insert("rating".to_string(), json!({"kind": "CSPF", "value": 5.0}));
    let mut spec = dx_spec("MSHP Cooler", params);
    let mut warnings = Vec::new();

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut warnings)
        .expect("a four-speed ductless CSPF mini-split resolves through the bridge");

    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("Park")),
        "the bridge is reported to the operator: {warnings:?}"
    );
    assert_eq!(
        spec.parameters.get("number_of_speeds"),
        Some(&json!(4)),
        "the declared stage count is preserved"
    );
}

/// CSPF is a cooling rating; a heating axis has no fixed-speed analytical
/// conversion or eligible variable-speed bridge.
#[test]
fn heating_cspf_rating_is_rejected() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("heating_capacity_w".to_string(), json!(24_000.0));
    params.insert("rating".to_string(), json!({"kind": "CSPF", "value": 5.0}));
    let mut spec = dx_spec("ASHP Heater", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("a heating CSPF rating must fail closed");
    assert!(err.to_string().contains("CSPF"), "{err}");
}

/// Measured capacities bypass stage fabrication, but they do not make the
/// fixed-speed CSPF conversion valid on a multi-speed unit. Without measured
/// or resolved stage EIRs there is no valid efficiency input.
#[test]
fn multi_speed_cspf_without_stage_eirs_is_rejected() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w_stage_0".to_string(), json!(8_000.0));
    params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("rating".to_string(), json!({"kind": "CSPF", "value": 5.0}));
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("multi-speed CSPF cannot use the fixed-speed EIR conversion");
    assert!(err.to_string().contains("stage EIR"), "{err}");
}

/// A scalar Room AC that declares multiple speeds fails closed instead of
/// having its stage table silently discarded by the scalar config.
#[test]
fn multi_speed_room_ac_is_refused() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
    params.insert("efficiency_eer".to_string(), json!(11.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    let mut spec = dx_spec("Room AC", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("a multi-speed Room AC must fail closed");
    assert!(
        err.to_string().contains("scalar"),
        "the error explains the scalar constraint: {err}"
    );
}

/// A Room AC that declares an explicit stage table is refused even when it
/// omits the speed count.
#[test]
fn room_ac_with_a_stage_table_is_refused() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("efficiency_eer".to_string(), json!(11.0));
    params.insert("cooling_capacity_w_stage_0".to_string(), json!(8_000.0));
    params.insert("cooling_capacity_w_stage_1".to_string(), json!(12_000.0));
    let mut spec = dx_spec("Room AC", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("a stage table on a scalar Room AC must fail closed");
    assert!(err.to_string().contains("scalar"), "{err}");
}

/// A COP rating reaches the multi-speed resolver as a COP query rather than
/// being silently read as the axis's primary kind. The shipped store carries
/// no COP family, so the axis fails closed to one speed with a warning naming
/// the requested kind.
#[test]
fn cop_rating_queries_the_cop_family() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    params.insert("rating".to_string(), json!({"kind": "COP", "value": 4.0}));
    let mut spec = dx_spec("ASHP Cooler", params);
    let mut warnings = Vec::new();

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut warnings)
        .expect("a COP-rated two-speed ASHP cooler resolves");

    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("requests COP 4")),
        "the COP rating reaches the resolver as a COP query: {warnings:?}"
    );
    assert_eq!(
        spec.parameters.get("number_of_speeds"),
        Some(&json!(1)),
        "a missing COP family collapses the axis to one speed"
    );
    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpCoolerConfig = typed(&spec);
    assert_eq!(
        cfg.common.cooling_eir,
        Some(0.25),
        "the COP rating must still supply the scalar EIR after the stage-table miss"
    );
}

/// The raw specific-COP channel reaches the same stage lookup as a typed
/// rating instead of being mistaken for a missing efficiency declaration.
#[test]
fn raw_cop_efficiency_uses_the_cop_stage_lookup() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    params.insert("efficiency_cop".to_string(), json!(4.0));
    let mut spec = dx_spec("ASHP Cooler", params);
    let mut warnings = Vec::new();

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut warnings)
        .expect("the raw COP efficiency resolves");

    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("requests COP 4")),
        "the raw COP value reaches the resolver: {warnings:?}"
    );
    assert_eq!(spec.parameters.get("number_of_speeds"), Some(&json!(1)));
    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpCoolerConfig = typed(&spec);
    assert_eq!(cfg.common.cooling_eir, Some(0.25));
}

/// A central air conditioner accepts a COP rating and converts it to EIR
/// directly, rather than applying the SEER/EER conversion a second time.
#[test]
fn central_ac_cop_rating_supplies_scalar_eir() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("rating".to_string(), json!({"kind": "COP", "value": 4.0}));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("a COP-rated central AC resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.eir, 0.25);
}

/// A room AC accepts the cooling-specific COP and kW/ton ratings that the
/// HPXML channel accepts, converting each to its scalar EIR exactly once.
#[test]
fn room_ac_cop_and_kw_per_ton_ratings_supply_scalar_eir() {
    let defaults = repo_defaults();
    for (kind, value, expected) in [
        ("COP", 4.0, 0.25),
        ("KW_PER_TON", 1.0, 3.412_141_633 / 12.0),
    ] {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("rating".to_string(), json!({"kind": kind, "value": value}));
        let mut spec = dx_spec("Room AC", params);

        resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .unwrap_or_else(|err| panic!("{kind} room AC resolves: {err}"));

        let cfg: RoomAcConfig = typed(&spec);
        assert_eq!(cfg.eir, expected, "{kind}");
    }
}

/// A rating from the wrong operating axis must not silently leave a heat
/// pump on its built-in scalar efficiency default.
#[test]
fn heat_pump_rejects_ratings_from_the_wrong_axis() {
    let defaults = repo_defaults();
    for (name, kind) in [("ASHP Heater", "SEER"), ("ASHP Cooler", "HSPF")] {
        let mut params = Map::new();
        let capacity_key = if name.ends_with("Heater") {
            "heating_capacity_w"
        } else {
            "cooling_capacity_w"
        };
        params.insert(capacity_key.to_string(), json!(24_000.0));
        params.insert("rating".to_string(), json!({"kind": kind, "value": 16.0}));
        let mut spec = dx_spec(name, params);

        let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .expect_err("a rating from the other operating axis must fail closed");
        assert!(err.to_string().contains(kind), "{name}: {err}");
    }
}

/// A heat-pump heater resolves on the heating axis with its backup capacity
/// preserved.
#[test]
fn ashp_heater_resolves_on_the_heating_axis() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("heating_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_hspf".to_string(), json!(9.0));
    params.insert("backup_capacity_w".to_string(), json!(10_000.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    let mut spec = dx_spec("ASHP Heater", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the two-speed ASHP heater resolves");

    assert_eq!(
        spec.parameters.get("backup_capacity_w"),
        Some(&json!(10_000.0))
    );
    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig = typed(&spec);
    assert_eq!(cfg.common.number_of_speeds, 2);
}

/// A typed spec with an `eir` but no stated efficiency keeps its caller-built
/// typed config and emits no spurious resolution warning.
#[test]
fn eir_only_spec_preserves_its_typed_config() {
    let defaults = repo_defaults();
    let cfg: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.30,
        "number_of_speeds": 1,
        "zone_id": 1,
    }))
    .expect("AC config deserializes");
    let eq_cfg = hares_equipment::EquipmentConfig::from_typed(
        "AC".to_string(),
        "Air Conditioner".to_string(),
        cfg,
    )
    .expect("AC config builds");
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("eir".to_string(), json!(0.30));
    let mut spec = dx_spec("Air Conditioner", params);
    spec.typed_config = Some(eq_cfg.clone());

    let mut warnings = Vec::new();
    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut warnings)
        .expect("an eir-only typed spec is a no-op");

    assert!(warnings.is_empty(), "no spurious warning: {warnings:?}");
    assert_eq!(
        spec.typed_config,
        Some(eq_cfg),
        "the typed config is preserved"
    );
}

/// Equipment the composition-time resolver does not own passes through
/// untouched.
#[test]
fn non_dx_equipment_is_left_untouched() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("heating_capacity_w".to_string(), json!(10_000.0));
    let mut spec = dx_spec("Gas Furnace", params);
    let before = spec.clone();

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("a non-DX spec is a no-op");
    assert_eq!(spec, before);
}

/// Custom curves replace only the default curve family; the declared rating
/// still supplies the multi-speed capacity and EIR tables.
#[test]
fn caller_curves_do_not_suppress_rating_based_stage_resolution() {
    let defaults = repo_defaults();
    let declared = json!({
        "stages": [{
            "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        }]
    });
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    params.insert("curves".to_string(), declared.clone());
    params.insert("shr_0".to_string(), json!(0.71));
    params.insert("shr_1".to_string(), json!(0.82));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("custom curves and a rating resolve together");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(2));
    assert_eq!(cfg.stage_eirs.as_ref().map(Vec::len), Some(2));
    assert_eq!(
        cfg.stage_shrs,
        Some(vec![0.71, 0.82]),
        "measured stage SHRs are not overwritten by the rating table"
    );
    assert_eq!(
        serde_json::to_value(cfg.curves).expect("curves serialize"),
        declared,
        "the caller's curve set remains authoritative"
    );
}

/// Legacy coefficient strings are caller-declared curves too: rating
/// resolution supplies stages without adding a conflicting typed curve set.
#[test]
fn legacy_curves_are_preserved_alongside_rating_based_stages() {
    let defaults = repo_defaults();
    let capacity = "[[1.0,0,0,0,0,0],[1.1,0,0,0,0,0]]";
    let eir = "[[1.0,0,0,0,0,0],[1.0,0,0,0,0,0]]";
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    params.insert("capacity_biquadratic_coeffs".to_string(), json!(capacity));
    params.insert("eir_biquadratic_coeffs".to_string(), json!(eir));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("legacy curves and a rating resolve together");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(2));
    assert_eq!(cfg.capacity_biquadratic_coeffs.as_deref(), Some(capacity));
    assert_eq!(cfg.eir_biquadratic_coeffs.as_deref(), Some(eir));
    assert!(cfg.curves.is_none());
}

/// A typed override that has already landed on the typed payload survives the
/// resolver's parameter-driven rebuild.
#[test]
fn resolution_preserves_landed_typed_overrides() {
    let defaults = repo_defaults();
    let cfg: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "shr": 0.81,
        "number_of_speeds": 2,
        "speed_control_mode": "TwoSpeedSetpoint",
        "zone_id": 1,
    }))
    .expect("AC config deserializes");
    let eq_cfg = hares_equipment::EquipmentConfig::from_typed(
        "AC".to_string(),
        "Air Conditioner".to_string(),
        cfg,
    )
    .expect("AC config builds");
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    let mut spec = dx_spec("Air Conditioner", params);
    spec.typed_config = Some(eq_cfg);
    spec.typed_overrides.insert("shr".to_string(), json!(0.81));

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the rated AC resolves");

    let resolved: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(resolved.shr, Some(0.81));
}

/// A landed override wins over the older value still present in the spec's
/// serialized parameter bag, including fields that drive stage resolution.
#[test]
fn landed_resolver_field_overrides_win_over_serialized_parameters() {
    let defaults = repo_defaults();
    let original: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "number_of_speeds": 2,
        "speed_control_mode": "TwoSpeedSetpoint",
        "zone_id": 1,
    }))
    .expect("original AC config deserializes");
    let mut spec = build_typed_spec(
        "Air Conditioner".to_string(),
        FuelType::Electric,
        original,
        &defaults,
    )
    .expect("typed spec builds");
    let landed: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.30,
        "number_of_speeds": 4,
        "speed_control_mode": "VariableSpeedIdeal",
        "zone_id": 1,
    }))
    .expect("landed AC config deserializes");
    spec.typed_config = Some(
        hares_equipment::EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            landed,
        )
        .expect("landed config builds"),
    );
    spec.typed_overrides.insert("eir".to_string(), json!(0.30));
    spec.typed_overrides
        .insert("number_of_speeds".to_string(), json!(4));
    spec.typed_overrides.insert(
        "speed_control_mode".to_string(),
        json!("VariableSpeedIdeal"),
    );
    spec.parameters
        .insert("rating".to_string(), json!({"kind": "SEER", "value": 22.0}));

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("landed resolver-field overrides resolve");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.eir, 0.30);
    assert!(
        cfg.stage_eirs.is_none(),
        "a landed scalar EIR override must not be shadowed by rating-fabricated stage EIRs"
    );
    assert_eq!(cfg.number_of_speeds, 4);
    assert_eq!(
        cfg.speed_control_mode,
        Some(hares_equipment::hvac::SpeedControlMode::VariableSpeedIdeal)
    );
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(4));
}

/// A direct typed Rust config's non-default speed count is a declaration,
/// even when its raw parameter bag does not duplicate that field. Only the
/// serde default of one stays eligible for rating-based count inference.
#[test]
fn typed_non_default_speed_count_drives_resolution_without_a_raw_duplicate() {
    let defaults = repo_defaults();
    let config: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "number_of_speeds": 4
    }))
    .expect("the four-speed typed config deserializes");
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    let mut spec = dx_spec("Air Conditioner", params);
    spec.typed_config = Some(
        hares_equipment::EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            config,
        )
        .expect("the typed config builds"),
    );

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the typed four-speed declaration resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.number_of_speeds, 4);
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(4));
}

/// Room AC has no consumer for a multi-stage EIR table or a two-speed control
/// mode, so either declaration is rejected instead of being silently dropped.
#[test]
fn room_ac_rejects_every_multispeed_stage_declaration() {
    let defaults = repo_defaults();
    for (key, value) in [
        ("cooling_eir_stage_0", json!(0.25)),
        ("speed_control_mode", json!("two_speed")),
    ] {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("efficiency_eer".to_string(), json!(11.0));
        params.insert(key.to_string(), value);
        if key == "cooling_eir_stage_0" {
            params.insert("cooling_eir_stage_1".to_string(), json!(0.30));
        }
        let mut spec = dx_spec("Room AC", params);

        let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .expect_err("a scalar Room AC cannot carry multi-speed declarations");
        assert!(err.to_string().contains("scalar"), "{key}: {err}");
    }
}

/// Autosizing defers absolute capacities and typed construction while keeping
/// the rating-derived ratios, EIRs, curves, and control metadata in the bag.
#[test]
fn autosize_resolution_populates_capacity_independent_parameters() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("autosize_cooling".to_string(), json!(true));
    // A scalar capacity may accompany the deferral (the Python constructor
    // permits it), but it must not materialize an absolute ladder that would
    // stale out when autosizing replaces the scalar.
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the autosized AC resolves its rating-independent fields");

    assert!(spec.typed_config.is_none());
    assert!(
        spec.parameters
            .contains_key("cooling_capacity_ratio_stage_0")
    );
    assert!(spec.parameters.contains_key("cooling_eir_stage_0"));
    assert!(spec.parameters["curves"].is_object());
    assert!(!spec.parameters.contains_key("cooling_capacity_w_stage_0"));
    assert_eq!(spec.parameters.get("autosize_cooling"), Some(&json!(true)));
    assert_eq!(
        spec.parameters.get("speed_control_mode"),
        Some(&json!("two_speed"))
    );
    let final_eir = spec.parameters["cooling_eir_stage_1"]
        .as_f64()
        .expect("the rating supplies a final-stage EIR");
    assert_eq!(
        spec.parameters.get("eir").and_then(Value::as_f64),
        Some(final_eir),
        "the capacity-independent scalar EIR is ready for the autosize rebuild"
    );

    spec.parameters
        .insert("cooling_capacity_w".to_string(), json!(24_000.0));
    spec.parameters.remove("autosize_cooling");
    let rebuilt = rebuild_hvac_typed_config(
        "Air Conditioner",
        &spec.parameters,
        &DuctDseParams::default(),
    )
    .expect("the autosize-safe bag rebuilds after capacity arrives");
    let cfg: CentralAirConditionerConfig = rebuilt.typed().expect("typed AC");
    assert_eq!(cfg.eir, final_eir);
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(2));
    assert!(cfg.curves.is_some());
}

/// Autosizing defers absolute capacity, not validation of the declared stage
/// ladder and control mode.
#[test]
fn autosize_contradictory_stage_counts_are_rejected() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("autosize_cooling".to_string(), json!(true));
    params.insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("cooling_eir_stage_0".to_string(), json!(0.30));
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("a one-entry EIR table contradicts two declared speeds");
    assert!(err.to_string().contains("stage_eirs"), "{err}");
}

/// An unsupported rating-based speed count is an input error, not a panic in
/// the curve family's 1/2/4-speed selector.
#[test]
fn unsupported_rating_speed_count_returns_an_error() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("number_of_speeds".to_string(), json!(3));
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("three-speed rating fabrication is unsupported");
    assert!(err.to_string().contains("number_of_speeds"), "{err}");
}

/// A fixed two-speed mode supplies its own stage count; a matching measured
/// table does not also need a redundant number_of_speeds declaration.
#[test]
fn fixed_speed_mode_supplies_the_count_for_a_matching_stage_table() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w_stage_0".to_string(), json!(8_000.0));
    params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
    params.insert("cooling_eir_stage_0".to_string(), json!(0.25));
    params.insert("cooling_eir_stage_1".to_string(), json!(0.30));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("a matching fixed mode and stage table resolve");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.number_of_speeds, 2);
    assert_eq!(cfg.stage_capacities_w, Some(vec![8_000.0, 24_000.0]));
}

/// An explicit variable-speed mode selects the variable-speed rating table
/// even when the caller leaves the redundant speed count unset.
#[test]
fn variable_speed_mode_without_count_resolves_four_speeds() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(22.0));
    params.insert("speed_control_mode".to_string(), json!("variable_speed"));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("an explicit variable-speed mode resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.number_of_speeds, 4);
    assert_eq!(cfg.curves.expect("variable curves").stages.len(), 4);
}

/// Control-mode text is an external input boundary: an unknown token must not
/// silently turn into the default control strategy.
#[test]
fn unknown_speed_control_mode_is_rejected() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("speed_control_mode".to_string(), json!("not_a_mode"));
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("an unknown control mode must fail closed");
    assert!(err.to_string().contains("speed_control_mode"), "{err}");
}

/// Contradictory fixed-speed modes and stage-table lengths fail at
/// composition rather than surviving until equipment initialization.
#[test]
fn contradictory_stage_counts_are_rejected() {
    let defaults = repo_defaults();
    let mut mode_params = Map::new();
    mode_params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    mode_params.insert("efficiency_seer".to_string(), json!(16.0));
    mode_params.insert("number_of_speeds".to_string(), json!(2));
    mode_params.insert("speed_control_mode".to_string(), json!("single_speed"));

    let mut table_params = Map::new();
    table_params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    table_params.insert("efficiency_seer".to_string(), json!(16.0));
    table_params.insert("number_of_speeds".to_string(), json!(2));
    table_params.insert("cooling_capacity_w_stage_0".to_string(), json!(24_000.0));
    table_params.insert("cooling_eir_stage_0".to_string(), json!(0.30));

    for (params, field) in [
        (mode_params, "speed_control_mode"),
        (table_params, "stage_capacities_w"),
    ] {
        let mut spec = dx_spec("Air Conditioner", params);
        let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .expect_err("a contradictory stage declaration must fail");
        assert!(err.to_string().contains(field), "{field}: {err}");
    }
}

/// Raw measured-EIR specs remain valid without a seasonal rating and build
/// the same scalar typed configs as their caller-constructed counterparts.
#[test]
fn raw_eir_specs_build_typed_configs_without_ratings() {
    let defaults = repo_defaults();

    for name in ["Air Conditioner", "Room AC"] {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("eir".to_string(), json!(0.31));
        let mut spec = dx_spec(name, params);
        resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .unwrap_or_else(|err| panic!("{name} measured EIR resolves: {err}"));
        if name == "Air Conditioner" {
            let cfg: CentralAirConditionerConfig = typed(&spec);
            assert_eq!(cfg.eir, 0.31);
        } else {
            let cfg: RoomAcConfig = typed(&spec);
            assert_eq!(cfg.eir, 0.31);
        }
    }

    let mut cooling = Map::new();
    cooling.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    cooling.insert("cooling_eir".to_string(), json!(0.29));
    let mut cooler = dx_spec("ASHP Cooler", cooling);
    resolve_dx_spec_with_defaults(&mut cooler, &defaults, &mut Vec::new())
        .expect("raw ASHP cooling EIR resolves");
    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpCoolerConfig = typed(&cooler);
    assert_eq!(cfg.common.cooling_eir, Some(0.29));

    let mut heating = Map::new();
    heating.insert("heating_capacity_w".to_string(), json!(24_000.0));
    heating.insert("heating_eir".to_string(), json!(0.28));
    let mut heater = dx_spec("ASHP Heater", heating);
    resolve_dx_spec_with_defaults(&mut heater, &defaults, &mut Vec::new())
        .expect("raw ASHP heating EIR resolves");
    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig = typed(&heater);
    assert_eq!(cfg.common.heating_eir, Some(0.28));
}

/// A typed spec's serialized capacity and control mode feed rating resolution
/// even though the HPXML parameter channel uses different key spellings.
#[test]
fn typed_spec_rating_resolves_against_the_typed_capacity() {
    let defaults = repo_defaults();
    let cfg: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "number_of_speeds": 2,
        "speed_control_mode": "TwoSpeedSetpoint",
        "hysteresis_c": 1.4,
        "min_oat_compressor_cooling_c": -12.0,
        "zone_id": 1,
    }))
    .expect("AC config deserializes");
    let mut spec = build_typed_spec(
        "Air Conditioner".to_string(),
        FuelType::Electric,
        cfg,
        &defaults,
    )
    .expect("typed spec builds");
    spec.instance_name = Some("Upstairs AC".to_string());
    spec.parameters
        .insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("a rated typed spec resolves");

    assert_eq!(
        spec.typed_config
            .as_ref()
            .map(|config| config.name.as_str()),
        Some("Upstairs AC"),
        "class dispatch must not consume the instance name"
    );
    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.capacity_w, 24_000.0);
    assert_eq!(cfg.number_of_speeds, 2);
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(2));
    assert_eq!(
        cfg.speed_control_mode,
        Some(hares_equipment::hvac::SpeedControlMode::TwoSpeedSetpoint)
    );
    assert_eq!(cfg.hysteresis_c, Some(1.4));
    assert_eq!(cfg.min_oat_compressor_cooling_c, Some(-12.0));
}

/// A typed config's serde-default one-speed count is not a declaration when
/// the spec's raw channel deliberately omitted it; the rating still infers
/// the stage count for the existing Python construction shape.
#[test]
fn typed_default_speed_count_does_not_suppress_rating_inference() {
    let defaults = repo_defaults();
    let cfg: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "zone_id": 1,
    }))
    .expect("AC config deserializes with its default speed count");
    let eq_cfg = hares_equipment::EquipmentConfig::from_typed(
        "AC".to_string(),
        "Air Conditioner".to_string(),
        cfg,
    )
    .expect("AC config builds");
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("rating".to_string(), json!({"kind": "SEER", "value": 22.0}));
    let mut spec = dx_spec("Air Conditioner", params);
    spec.typed_config = Some(eq_cfg);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("an undeclared speed count infers from the rating");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.number_of_speeds, 4);
    assert_eq!(cfg.stage_capacities_w.as_ref().map(Vec::len), Some(4));
}

/// An explicit two-speed control strategy is semantic configuration, not just
/// a stage-count declaration, and survives rating-based resolution.
#[test]
fn typed_two_speed_alternating_mode_is_preserved() {
    let defaults = repo_defaults();
    let cfg: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "number_of_speeds": 2,
        "speed_control_mode": "TwoSpeedAlternating",
        "zone_id": 1,
    }))
    .expect("AC config deserializes");
    let mut spec = build_typed_spec(
        "Air Conditioner".to_string(),
        FuelType::Electric,
        cfg,
        &defaults,
    )
    .expect("typed spec builds");
    spec.parameters
        .insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the alternating two-speed AC resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(
        cfg.speed_control_mode,
        Some(hares_equipment::hvac::SpeedControlMode::TwoSpeedAlternating)
    );
}

/// The heater's minimum compressor fraction is both a resolution input and a
/// typed output field, so it survives the selective typed-config rebuild.
#[test]
fn typed_resolution_preserves_min_compressor_fraction() {
    let defaults = repo_defaults();
    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig =
        serde_json::from_value(json!({
            "heating_capacity_w": 24_000.0,
            "heating_eir": 0.25,
            "backup_capacity_w": 24_000.0,
            "backup_eir": 1.0,
            "number_of_speeds": 4,
            "is_mini_split": true,
            "zone_id": 1,
        }))
        .expect("mini-split heater config deserializes");
    let mut spec = build_typed_spec(
        "MSHP Heater".to_string(),
        FuelType::Electric,
        cfg,
        &defaults,
    )
    .expect("typed heater spec builds");
    spec.parameters
        .insert("rating".to_string(), json!({"kind": "HSPF", "value": 9.0}));
    spec.parameters
        .insert("min_compressor_fraction".to_string(), json!(0.25));

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the mini-split heater resolves");

    let cfg: hares_equipment::hvac::heat_pump_config::HeatPumpHeaterConfig = typed(&spec);
    assert_eq!(cfg.common.min_compressor_fraction, Some(0.25));
}

/// Typed measured stage arrays bypass rating fabrication just like indexed
/// raw stage parameters and retain their scalar capacity and EIR anchors.
#[test]
fn typed_measured_stage_arrays_are_preserved() {
    let defaults = repo_defaults();
    let cfg: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.30,
        "number_of_speeds": 2,
        "speed_control_mode": "TwoSpeedSetpoint",
        "stage_capacities_w": [8_000.0, 24_000.0],
        "stage_eirs": [0.25, 0.30],
        "zone_id": 1,
    }))
    .expect("AC config deserializes");
    let mut spec = build_typed_spec(
        "Air Conditioner".to_string(),
        FuelType::Electric,
        cfg,
        &defaults,
    )
    .expect("typed spec builds");
    spec.parameters
        .insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));
    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("typed measured stages resolve");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(cfg.stage_capacities_w, Some(vec![8_000.0, 24_000.0]));
    assert_eq!(cfg.stage_eirs, Some(vec![0.25, 0.30]));
    assert_eq!(cfg.capacity_w, 24_000.0);
    assert_eq!(cfg.eir, 0.30);
}

/// A declared rating is the current efficiency declaration. An older
/// efficiency channel on the raw spec must not silently win the stage lookup.
#[test]
fn declared_rating_supersedes_stale_efficiency_channels() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("number_of_speeds".to_string(), json!(2));
    params.insert("speed_control_mode".to_string(), json!("two_speed"));
    params.insert("efficiency_seer".to_string(), json!(22.0));
    params.insert("rating".to_string(), json!({"kind": "EER", "value": 11.0}));
    let mut spec = dx_spec("Air Conditioner", params);
    let mut warnings = Vec::new();

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut warnings)
        .expect("the declared EER rating resolves against the EER family");

    assert_eq!(
        spec.parameters.get("cooling_efficiency_units"),
        Some(&json!("EER"))
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.message.contains("requests EER 11")),
        "the lookup uses the declared EER, not the stale SEER: {warnings:?}"
    );
    assert_eq!(
        spec.parameters.get("number_of_speeds"),
        Some(&json!(1)),
        "the shipped store has no two-speed EER family, so the EER miss falls back to one speed"
    );
}

/// A measured EIR table must describe the same ladder the equipment will
/// build, including a mini-split's generated fallback ladder.
#[test]
fn stage_eirs_without_a_matching_capacity_ladder_are_rejected() {
    let defaults = repo_defaults();
    for (name, declared_speeds) in [("Air Conditioner", Some(2)), ("MSHP Cooler", None)] {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(9_000.0));
        params.insert("cooling_eir_stage_0".to_string(), json!(0.30));
        params.insert("cooling_eir_stage_1".to_string(), json!(0.25));
        if let Some(speeds) = declared_speeds {
            params.insert("number_of_speeds".to_string(), json!(speeds));
        }
        let mut spec = dx_spec(name, params);

        let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .expect_err("two EIRs cannot describe a different runtime capacity ladder");
        assert!(err.to_string().contains("stage"), "{name}: {err}");
    }
}

/// A caller-declared measured scalar EIR wins over a co-declared seasonal
/// rating across every DX class: no rating-derived `stage_eirs` table is
/// fabricated to shadow it, and scalar ACs/ASHPs are not promoted to
/// multi-speed solely from the seasonal rating.
#[test]
fn measured_scalar_eir_wins_over_seasonal_rating_across_dx_classes() {
    use hares_equipment::hvac::heat_pump_config::{HeatPumpCoolerConfig, HeatPumpHeaterConfig};

    let defaults = repo_defaults();

    // Central AC with explicit scalar EIR + SEER 16: stays single-speed and
    // preserves scalar EIR 0.30 without fabricated stage_eirs.
    let mut ac_params = Map::new();
    ac_params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    ac_params.insert("eir".to_string(), json!(0.30));
    ac_params.insert("efficiency_seer".to_string(), json!(16.0));
    let mut ac = dx_spec("Air Conditioner", ac_params);
    resolve_dx_spec_with_defaults(&mut ac, &defaults, &mut Vec::new())
        .expect("central AC with measured EIR + SEER resolves");
    let ac_cfg: CentralAirConditionerConfig = typed(&ac);
    assert_eq!(ac_cfg.eir, 0.30);
    assert!(ac_cfg.stage_eirs.is_none());
    assert!(ac_cfg.stage_capacities_w.is_none());
    assert_eq!(ac_cfg.number_of_speeds, 1);
    assert_eq!(ac_cfg.speed_control_mode, None);

    // Room AC with explicit scalar EIR + EER 11: measured EIR wins.
    let mut room_params = Map::new();
    room_params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
    room_params.insert("eir".to_string(), json!(0.30));
    room_params.insert("efficiency_eer".to_string(), json!(11.0));
    let mut room = dx_spec("Room AC", room_params);
    resolve_dx_spec_with_defaults(&mut room, &defaults, &mut Vec::new())
        .expect("room AC with measured EIR + EER resolves");
    let room_cfg: RoomAcConfig = typed(&room);
    assert_eq!(room_cfg.eir, 0.30);

    // ASHP Cooler and MSHP Cooler with explicit cooling_eir + SEER 18.
    for (name, expected_stages) in [("ASHP Cooler", None), ("MSHP Cooler", Some(4))] {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.30));
        params.insert("efficiency_seer".to_string(), json!(18.0));
        let mut spec = dx_spec(name, params);
        resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .unwrap_or_else(|err| panic!("{name} resolves: {err}"));
        let cfg: HeatPumpCoolerConfig = typed(&spec);
        assert_eq!(cfg.common.cooling_eir, Some(0.30), "{name} scalar EIR wins");
        assert!(
            cfg.common.stage_cooling_eirs.is_none(),
            "{name} must not fabricate stage_cooling_eirs over measured cooling_eir"
        );
        assert_eq!(
            cfg.common.stage_cooling_capacities_w.as_ref().map(Vec::len),
            expected_stages,
            "{name} stage count"
        );
    }

    // ASHP Heater and MSHP Heater with explicit heating_eir + HSPF 10.
    for (name, expected_stages) in [("ASHP Heater", None), ("MSHP Heater", Some(4))] {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(24_000.0));
        params.insert("heating_eir".to_string(), json!(0.35));
        params.insert("efficiency_hspf".to_string(), json!(10.0));
        if name == "ASHP Heater" {
            params.insert("backup_capacity_w".to_string(), json!(5_000.0));
        }
        let mut spec = dx_spec(name, params);
        resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
            .unwrap_or_else(|err| panic!("{name} resolves: {err}"));
        let cfg: HeatPumpHeaterConfig = typed(&spec);
        assert_eq!(cfg.common.heating_eir, Some(0.35), "{name} scalar EIR wins");
        assert!(
            cfg.common.stage_heating_eirs.is_none(),
            "{name} must not fabricate stage_heating_eirs over measured heating_eir"
        );
        assert_eq!(
            cfg.common.stage_heating_capacities_w.as_ref().map(Vec::len),
            expected_stages,
            "{name} stage count"
        );
    }
}

/// A caller-declared `secondary_pf` reaches the rebuilt typed config through
/// the composition-time resolver, so a rated or DX-extended unit never drops
/// the override during the typed-config rebuild.
#[test]
fn secondary_pf_survives_dx_typed_config_rebuild() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert("secondary_pf".to_string(), json!({"fan": 0.5}));
    let mut spec = dx_spec("Air Conditioner", params);

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the AC with a secondary_pf override resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    let pf = cfg
        .secondary_pf
        .expect("the rebuilt typed config keeps secondary_pf");
    assert_eq!(pf.fan, Some(0.5));
    assert_eq!(pf.pump, None);
}

/// A malformed `secondary_pf` payload fails closed during the rebuild rather
/// than being silently dropped.
#[test]
fn secondary_pf_malformed_dx_rebuild_fails_closed() {
    let defaults = repo_defaults();
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("efficiency_seer".to_string(), json!(16.0));
    params.insert(
        "secondary_pf".to_string(),
        json!({"fan": 0.5, "not_a_component": 0.9}),
    );
    let mut spec = dx_spec("Air Conditioner", params);

    let err = resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect_err("an unknown nested key fails closed");
    assert!(err.to_string().contains("secondary_pf"), "{err}");
}

/// The electric furnace and electric boiler builders carry their fan and pump
/// overrides through `rebuild_hvac_typed_config`, the autosize rebuild seam.
#[test]
fn secondary_pf_rebuild_reaches_furnace_and_boiler_builders() {
    let params = Map::from_iter([
        ("heating_capacity_w".to_string(), json!(10_000.0)),
        ("heating_efficiency".to_string(), json!(1.0)),
        ("secondary_pf".to_string(), json!({"fan": 0.5})),
    ]);
    let rebuilt = rebuild_hvac_typed_config("Electric Furnace", &params, &DuctDseParams::default())
        .expect("the electric furnace rebuilds with secondary_pf");
    let cfg: ElectricFurnaceConfig = rebuilt.typed().expect("typed furnace");
    assert_eq!(cfg.secondary_pf.and_then(|pf| pf.fan), Some(0.5));

    let params = Map::from_iter([
        ("heating_capacity_w".to_string(), json!(10_000.0)),
        ("heating_efficiency".to_string(), json!(1.0)),
        ("secondary_pf".to_string(), json!({"pump": 0.5})),
    ]);
    let rebuilt = rebuild_hvac_typed_config("Electric Boiler", &params, &DuctDseParams::default())
        .expect("the electric boiler rebuilds with secondary_pf");
    let cfg: ElectricBoilerConfig = rebuilt.typed().expect("typed boiler");
    assert_eq!(cfg.secondary_pf.and_then(|pf| pf.pump), Some(0.5));
}

/// A secondary PF already present on the typed payload survives a rating-driven
/// rebuild even when the raw parameter bag does not duplicate it. This is the
/// state after a spec-level typed override lands on an existing config.
#[test]
fn secondary_pf_on_existing_typed_config_survives_rating_rebuild() {
    let defaults = repo_defaults();
    let config: CentralAirConditionerConfig = serde_json::from_value(json!({
        "capacity_w": 24_000.0,
        "eir": 0.22,
        "secondary_pf": {"fan": 0.5},
        "zone_id": 1,
    }))
    .expect("AC config with secondary PF deserializes");
    let mut params = Map::new();
    params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
    params.insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));
    let mut spec = dx_spec("Air Conditioner", params);
    spec.typed_config = Some(
        hares_equipment::EquipmentConfig::from_typed(
            "AC".to_string(),
            "Air Conditioner".to_string(),
            config,
        )
        .expect("the typed config builds"),
    );

    resolve_dx_spec_with_defaults(&mut spec, &defaults, &mut Vec::new())
        .expect("the rated typed AC resolves");

    let cfg: CentralAirConditionerConfig = typed(&spec);
    assert_eq!(
        cfg.secondary_pf.and_then(|pf| pf.fan),
        Some(0.5),
        "the rebuild must retain the typed payload's secondary PF"
    );
}

/// The room AC and heat-pump rebuilders use the same strict parameter helper,
/// including every source variant those builders serve.
#[test]
fn secondary_pf_rebuild_reaches_room_ac_and_heat_pump_builders() {
    let secondary = json!({"fan": 0.5});
    let room_params = Map::from_iter([
        ("cooling_capacity_w".to_string(), json!(10_000.0)),
        ("eir".to_string(), json!(0.3)),
        ("secondary_pf".to_string(), secondary.clone()),
    ]);
    let rebuilt = rebuild_hvac_typed_config("Room AC", &room_params, &DuctDseParams::default())
        .expect("the room AC rebuilds with secondary_pf");
    let cfg: RoomAcConfig = rebuilt.typed().expect("typed room AC");
    assert_eq!(cfg.secondary_pf.and_then(|pf| pf.fan), Some(0.5));

    for name in ["ASHP Heater", "MSHP Heater", "GSHP Heater", "WSHP Heater"] {
        let params = Map::from_iter([
            ("heating_capacity_w".to_string(), json!(10_000.0)),
            ("heating_eir".to_string(), json!(0.3)),
            ("backup_capacity_w".to_string(), json!(5_000.0)),
            ("secondary_pf".to_string(), secondary.clone()),
        ]);
        let rebuilt = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
            .unwrap_or_else(|err| panic!("{name} rebuilds with secondary_pf: {err}"));
        let cfg: hares_equipment::HeatPumpHeaterConfig =
            rebuilt.typed().expect("typed heat-pump heater");
        assert_eq!(cfg.common.secondary_pf.and_then(|pf| pf.fan), Some(0.5));
    }

    for name in ["ASHP Cooler", "MSHP Cooler", "GSHP Cooler", "WSHP Cooler"] {
        let params = Map::from_iter([
            ("cooling_capacity_w".to_string(), json!(10_000.0)),
            ("cooling_eir".to_string(), json!(0.3)),
            ("secondary_pf".to_string(), secondary.clone()),
        ]);
        let rebuilt = rebuild_hvac_typed_config(name, &params, &DuctDseParams::default())
            .unwrap_or_else(|err| panic!("{name} rebuilds with secondary_pf: {err}"));
        let cfg: hares_equipment::HeatPumpCoolerConfig =
            rebuilt.typed().expect("typed heat-pump cooler");
        assert_eq!(cfg.common.secondary_pf.and_then(|pf| pf.fan), Some(0.5));
    }
}

/// Composition-time DX resolution on a heat-pump cooler merges only cooling
/// axis fields, preserving companion heating fields already on the typed
/// payload.
#[test]
fn cooler_dx_rebuild_preserves_companion_heating_axis_fields() {
    use hares_equipment::hvac::heat_pump_config::{HeatPumpCommonConfig, HeatPumpCoolerConfig};

    let cooler = HeatPumpCoolerConfig {
        common: HeatPumpCommonConfig {
            heating_capacity_w: Some(10_000.0),
            heating_eir: Some(0.33),
            stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
            stage_heating_eirs: Some(vec![0.40, 0.33]),
            cooling_capacity_w: None,
            stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
            stage_cooling_eirs: Some(vec![0.30, 0.20]),
            zone_id: Some(1),
            ..HeatPumpCommonConfig::default()
        },
        ..HeatPumpCoolerConfig::default()
    };
    let typed_cfg = hares_equipment::EquipmentConfig::from_typed(
        "HP Cooler".to_string(),
        "ASHP Cooler".to_string(),
        cooler,
    )
    .expect("typed cooler builds");

    let mut params = Map::new();
    params.insert("zone_id".to_string(), json!(1));
    let mut spec = dx_spec("ASHP Cooler", params);
    spec.instance_name = Some("HP Cooler".to_string());
    spec.typed_config = Some(typed_cfg);

    resolve_dx_spec_with_defaults(&mut spec, &DefaultsStore::empty(), &mut Vec::new())
        .expect("cooler resolution succeeds");

    let cfg: HeatPumpCoolerConfig = typed(&spec);
    assert_eq!(
        cfg.common.heating_capacity_w,
        Some(10_000.0),
        "companion heating_capacity_w must survive cooler DX rebuild"
    );
    assert_eq!(
        cfg.common.heating_eir,
        Some(0.33),
        "companion heating_eir must survive cooler DX rebuild"
    );
    assert_eq!(
        cfg.common.stage_heating_capacities_w,
        Some(vec![5_000.0, 10_000.0]),
        "companion stage_heating_capacities_w must survive cooler DX rebuild"
    );
    assert_eq!(
        cfg.common.stage_heating_eirs,
        Some(vec![0.40, 0.33]),
        "companion stage_heating_eirs must survive cooler DX rebuild"
    );
    assert_eq!(
        cfg.common.cooling_capacity_w,
        Some(12_000.0),
        "resolved cooling scalar capacity derives from the final cooling stage"
    );
    assert_eq!(
        cfg.common.stage_cooling_capacities_w,
        Some(vec![6_000.0, 12_000.0]),
        "own-axis cooling stage ladder survives"
    );
}

/// Composition-time DX resolution on a heat-pump heater merges only heating
/// axis fields, preserving companion cooling fields already on the typed
/// payload.
#[test]
fn heater_dx_rebuild_preserves_companion_cooling_axis_fields() {
    use hares_equipment::hvac::heat_pump_config::{HeatPumpCommonConfig, HeatPumpHeaterConfig};

    let heater = HeatPumpHeaterConfig {
        common: HeatPumpCommonConfig {
            cooling_capacity_w: Some(12_000.0),
            cooling_eir: Some(0.28),
            stage_cooling_capacities_w: Some(vec![6_000.0, 12_000.0]),
            stage_cooling_eirs: Some(vec![0.32, 0.28]),
            shr: Some(0.76),
            heating_capacity_w: None,
            stage_heating_capacities_w: Some(vec![5_000.0, 10_000.0]),
            stage_heating_eirs: Some(vec![0.40, 0.33]),
            backup_capacity_w: Some(5_000.0),
            zone_id: Some(1),
            ..HeatPumpCommonConfig::default()
        },
        ..HeatPumpHeaterConfig::default()
    };
    let typed_cfg = hares_equipment::EquipmentConfig::from_typed(
        "HP Heater".to_string(),
        "ASHP Heater".to_string(),
        heater,
    )
    .expect("typed heater builds");

    let mut params = Map::new();
    params.insert("zone_id".to_string(), json!(1));
    params.insert("backup_capacity_w".to_string(), json!(5_000.0));
    let mut spec = dx_spec("ASHP Heater", params);
    spec.instance_name = Some("HP Heater".to_string());
    spec.typed_config = Some(typed_cfg);

    resolve_dx_spec_with_defaults(&mut spec, &DefaultsStore::empty(), &mut Vec::new())
        .expect("heater resolution succeeds");

    let cfg: HeatPumpHeaterConfig = typed(&spec);
    assert_eq!(
        cfg.common.cooling_capacity_w,
        Some(12_000.0),
        "companion cooling_capacity_w must survive heater DX rebuild"
    );
    assert_eq!(
        cfg.common.cooling_eir,
        Some(0.28),
        "companion cooling_eir must survive heater DX rebuild"
    );
    assert_eq!(
        cfg.common.stage_cooling_capacities_w,
        Some(vec![6_000.0, 12_000.0]),
        "companion stage_cooling_capacities_w must survive heater DX rebuild"
    );
    assert_eq!(
        cfg.common.stage_cooling_eirs,
        Some(vec![0.32, 0.28]),
        "companion stage_cooling_eirs must survive heater DX rebuild"
    );
    assert_eq!(
        cfg.common.shr,
        Some(0.76),
        "companion shr must survive heater DX rebuild"
    );
    assert_eq!(
        cfg.common.heating_capacity_w,
        Some(10_000.0),
        "resolved heating scalar capacity derives from the final heating stage"
    );
    assert_eq!(
        cfg.common.stage_heating_capacities_w,
        Some(vec![5_000.0, 10_000.0]),
        "own-axis heating stage ladder survives"
    );
}
