//! Behavioral tests for the heat-pump heater wrappers' resolved-parameter
//! read-back: a multi-stage ladder reports its full-load top stage's rated
//! capacity and EIR, including when the scalar `heating_eir` is omitted and
//! resolved from `stage_heating_eirs`.

use super::*;

/// Read one named resolved parameter's value off an initialized heater.
fn reported_parameter(eq: &dyn Equipment, name: &str) -> f64 {
    eq.resolved_parameters()
        .iter()
        .find(|parameter| parameter.name == name)
        .unwrap_or_else(|| panic!("the heater must report {name}"))
        .value
}

/// Every heat-pump heater wrapper reports the top stage of a two-stage
/// ladder: `rated_capacity_w` is the ladder's maximum delivery point and
/// `rated_eir` its top-stage EIR, with the scalar `heating_eir` omitted so
/// the value resolves from `stage_heating_eirs`.
#[test]
fn heaters_report_the_top_stage_rated_capacity_and_eir() {
    for class in ["ASHP Heater", "MSHP Heater", "GSHP Heater", "WSHP Heater"] {
        let mut typed = heater_typed_config();
        typed.common.heating_eir = None;
        typed.common.stage_heating_capacities_w = Some(vec![6_000.0, 9_000.0]);
        typed.common.stage_heating_eirs = Some(vec![0.30, 0.25]);
        typed.common.number_of_speeds = 2;
        let cfg = EquipmentConfig::from_typed("HP Heater".to_string(), class.to_string(), typed)
            .unwrap_or_else(|error| panic!("{class} two-stage config builds: {error}"));

        let mut eq: Box<dyn Equipment> = match class {
            "ASHP Heater" => Box::new(ASHPHeater::new(cfg.clone())),
            "MSHP Heater" => Box::new(MinisplitHeater::new(cfg.clone())),
            "GSHP Heater" => Box::new(GshpHeater::new(cfg.clone())),
            "WSHP Heater" => Box::new(WshpHeater::new(cfg.clone())),
            _ => unreachable!("the case list names every heater wrapper"),
        };
        let environment = env(18.0, 5.0, 0.004);
        eq.init(&cfg, &environment)
            .unwrap_or_else(|error| panic!("{class} two-stage init succeeds: {error}"));

        let capacity = reported_parameter(eq.as_ref(), "rated_capacity_w");
        let eir = reported_parameter(eq.as_ref(), "rated_eir");
        assert_eq!(
            capacity, 9_000.0,
            "{class} must report the top stage's capacity, not Stage 0's 6_000 W"
        );
        assert_eq!(
            eir, 0.25,
            "{class} must report the top stage's EIR, not Stage 0's 0.30"
        );
    }
}
