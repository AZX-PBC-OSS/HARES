use std::collections::BTreeMap;

use hares_types::{EndUse, OperatingMode};
use serde::Deserialize;

use super::metrics::{
    METRIC_ANNUAL_WATER_HEATER_ENERGY, ParquetSide, ReconciledInstance, require_finite_series,
};

/// The HARES heat-pump water heater's operating-mode column, the roster's
/// HPWH instance name plus the catalogue's mode suffix.
const HPWH_MODE_COLUMN: &str = "Heat Pump Water Heater Mode (-)";
/// The OCHRE heat-pump water heater's verbosity-7 columns the reference
/// side's active-compressor and no-backup gates read: the compressor duty
/// fraction, its capacity, and the heat actually delivered to the tank.
const OCHRE_HPWH_ON_FRACTION_COLUMN: &str = "Water Heating Heat Pump On Fraction (-)";
const OCHRE_HPWH_MAX_CAPACITY_COLUMN: &str = "Water Heating Heat Pump Max Capacity (W)";
const OCHRE_HPWH_DELIVERED_COLUMN: &str = "Water Heating Delivered (W)";

/// The `[water_heater]` active-compressor precondition. Declaring the
/// section enables the gate and requires `min_compressor_steps` explicitly;
/// `allow_backup_element` defaults to `false`, so omitting it enforces the
/// strict no-takeover gate.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct WaterHeaterFixturePolicy {
    pub(super) min_compressor_steps: usize,
    #[serde(default)]
    pub(super) allow_backup_element: bool,
}

/// The compressor step counts a `[water_heater]` active-compressor
/// precondition observed on both sides, for the fixture's observability line.
#[derive(Debug)]
pub(super) struct ActiveCompressorObservation {
    pub(super) actual_steps: usize,
    pub(super) reference_steps: usize,
    pub(super) total: usize,
}

/// Validates the active-compressor policy against the prepared roster and
/// window before the fixture is simulated.
pub(super) fn validate_active_compressor_authoring(
    policy: &WaterHeaterFixturePolicy,
    roster: &[ReconciledInstance],
    expected_rows: usize,
    fixture_id: &str,
) -> Result<(), String> {
    if policy.min_compressor_steps == 0 {
        return Err(format!(
            "fixture={fixture_id} [water_heater] needs a positive min_compressor_steps"
        ));
    }
    if policy.min_compressor_steps > expected_rows {
        return Err(format!(
            "fixture={fixture_id} [water_heater] min_compressor_steps {} exceeds the window's \
             {expected_rows} steps",
            policy.min_compressor_steps
        ));
    }

    const HPWH_NAME: &str = "Heat Pump Water Heater";
    let water_heating: Vec<&ReconciledInstance> = roster
        .iter()
        .filter(|instance| instance.end_use == EndUse::WATER_HEATING)
        .collect();
    if water_heating.len() != 1 || water_heating[0].name != HPWH_NAME {
        return Err(format!(
            "fixture={fixture_id} [water_heater] needs exactly one water-heating instance named \
             '{HPWH_NAME}', got {:?}",
            water_heating
                .iter()
                .map(|instance| instance.name.as_str())
                .collect::<Vec<_>>()
        ));
    }
    Ok(())
}

/// Enforces a fixture's `[water_heater]` active-compressor precondition on
/// both sides before its water-heating comparison is accepted, returning the
/// observed compressor step counts for the fixture's observability line.
///
/// Every gate fails closed, naming the fixture and the violated condition:
/// the roster must declare exactly one Heat Pump Water Heater and the
/// declared minimum must be a positive step count the window can hold; HARES
/// must run at least `min_compressor_steps` steps in
/// `OperatingMode::HeatPumpWH` and, unless a backup element is allowed, take
/// over in neither `BackupElement` nor `HeatingHPAndER`; OCHRE must carry a
/// finite `[0, 1]` heat-pump on-fraction with at least that many positive
/// steps and, unless a backup element is allowed, never deliver more heat
/// than the running compressor's capacity.
pub(super) fn require_active_compressor(
    policy: &WaterHeaterFixturePolicy,
    roster: &[ReconciledInstance],
    actual: &BTreeMap<String, Vec<Option<f64>>>,
    reference: &BTreeMap<String, Vec<Option<f64>>>,
    expected_rows: usize,
    fixture_id: &str,
) -> Result<ActiveCompressorObservation, String> {
    validate_active_compressor_authoring(policy, roster, expected_rows, fixture_id)?;

    let metric = METRIC_ANNUAL_WATER_HEATER_ENERGY;
    let modes = require_finite_series(
        actual,
        HPWH_MODE_COLUMN,
        expected_rows,
        fixture_id,
        metric,
        ParquetSide::Actual.label(),
    )?;
    let hp_code = OperatingMode::HeatPumpWH.as_code();
    let backup_codes = [
        OperatingMode::BackupElement.as_code(),
        OperatingMode::HeatingHPAndER.as_code(),
    ];
    let actual_steps = modes.iter().filter(|mode| **mode == hp_code).count();
    if actual_steps < policy.min_compressor_steps {
        return Err(format!(
            "fixture={fixture_id} [water_heater] HARES ran {actual_steps} HeatPumpWH steps, below \
             the required {}",
            policy.min_compressor_steps
        ));
    }
    if !policy.allow_backup_element {
        let backup_steps = modes
            .iter()
            .filter(|mode| backup_codes.contains(mode))
            .count();
        if backup_steps != 0 {
            return Err(format!(
                "fixture={fixture_id} [water_heater] HARES took over with a backup element on \
                 {backup_steps} steps, but allow_backup_element = false"
            ));
        }
    }

    let on_fraction = require_finite_series(
        reference,
        OCHRE_HPWH_ON_FRACTION_COLUMN,
        expected_rows,
        fixture_id,
        metric,
        ParquetSide::Reference.label(),
    )?;
    for (row, fraction) in on_fraction.iter().enumerate() {
        if !(0.0..=1.0).contains(fraction) {
            return Err(format!(
                "fixture={fixture_id} [water_heater] OCHRE heat-pump on-fraction row {row} is \
                 {fraction}, outside [0.0, 1.0]"
            ));
        }
    }
    let reference_steps = on_fraction
        .iter()
        .filter(|fraction| **fraction > 0.0)
        .count();
    if reference_steps < policy.min_compressor_steps {
        return Err(format!(
            "fixture={fixture_id} [water_heater] OCHRE ran {reference_steps} heat-pump steps, \
             below the required {}",
            policy.min_compressor_steps
        ));
    }
    if !policy.allow_backup_element {
        let capacity = require_finite_series(
            reference,
            OCHRE_HPWH_MAX_CAPACITY_COLUMN,
            expected_rows,
            fixture_id,
            metric,
            ParquetSide::Reference.label(),
        )?;
        let delivered = require_finite_series(
            reference,
            OCHRE_HPWH_DELIVERED_COLUMN,
            expected_rows,
            fixture_id,
            metric,
            ParquetSide::Reference.label(),
        )?;
        for row in 0..expected_rows {
            let hp_delivered = capacity[row] * on_fraction[row];
            let tolerance = 1e-6 * capacity[row].abs().max(1.0);
            if delivered[row] > hp_delivered + tolerance {
                return Err(format!(
                    "fixture={fixture_id} [water_heater] OCHRE delivered {} W at row {row}, above \
                     the heat pump's {hp_delivered} W capacity, so a backup element took over while \
                     allow_backup_element = false",
                    delivered[row]
                ));
            }
        }
    }

    Ok(ActiveCompressorObservation {
        actual_steps,
        reference_steps,
        total: expected_rows,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use hares_types::{EndUse, FuelType, OperatingMode};

    use super::super::metrics::{ReconciledInstance, option_frame};
    use super::super::parse_fixture_config;
    use super::{
        HPWH_MODE_COLUMN, OCHRE_HPWH_DELIVERED_COLUMN, OCHRE_HPWH_MAX_CAPACITY_COLUMN,
        OCHRE_HPWH_ON_FRACTION_COLUMN, WaterHeaterFixturePolicy, require_active_compressor,
    };

    const ROWS: usize = 60;

    fn policy(min_compressor_steps: usize, allow_backup_element: bool) -> WaterHeaterFixturePolicy {
        WaterHeaterFixturePolicy {
            min_compressor_steps,
            allow_backup_element,
        }
    }

    fn hpwh_roster() -> Vec<ReconciledInstance> {
        vec![ReconciledInstance {
            name: "Heat Pump Water Heater".to_string(),
            end_use: EndUse::WATER_HEATING,
            fuel: FuelType::Electric,
            is_hp_heater: false,
        }]
    }

    fn actual(modes: Vec<f64>) -> BTreeMap<String, Vec<Option<f64>>> {
        option_frame(&[(HPWH_MODE_COLUMN, modes.into_iter().map(Some).collect())])
    }

    /// The reference OCHRE emits on the active fixture: the compressor runs
    /// every step and delivers exactly its capacity.
    fn active_reference() -> BTreeMap<String, Vec<Option<f64>>> {
        option_frame(&[
            (OCHRE_HPWH_ON_FRACTION_COLUMN, vec![Some(1.0); ROWS]),
            (OCHRE_HPWH_MAX_CAPACITY_COLUMN, vec![Some(1500.0); ROWS]),
            (OCHRE_HPWH_DELIVERED_COLUMN, vec![Some(1500.0); ROWS]),
        ])
    }

    /// A HARES mode series that runs the compressor every step except where
    /// an override replaces it.
    fn compressor_modes(overrides: &[(usize, OperatingMode)]) -> Vec<f64> {
        let mut modes = vec![OperatingMode::HeatPumpWH.as_code(); ROWS];
        for (row, mode) in overrides {
            modes[*row] = mode.as_code();
        }
        modes
    }

    #[test]
    fn water_heater_section_enables_strict_gate_without_explicit_allow_backup_flag() {
        let config = parse_fixture_config("[water_heater]\nmin_compressor_steps = 30\n")
            .expect("a [water_heater] section naming min_compressor_steps must parse");
        let parsed_policy = config
            .water_heater
            .as_ref()
            .expect("declaring [water_heater] must enable the policy without a redundant flag");
        assert_eq!(
            *parsed_policy,
            WaterHeaterFixturePolicy {
                min_compressor_steps: 30,
                allow_backup_element: false,
            }
        );

        let err = require_active_compressor(
            parsed_policy,
            &hpwh_roster(),
            &actual(compressor_modes(&[(5, OperatingMode::BackupElement)])),
            &active_reference(),
            ROWS,
            "fixture-parsed",
        )
        .expect_err("omitting allow_backup_element must enforce the strict no-takeover gate");
        assert!(err.contains("allow_backup_element = false"), "{err}");

        let err = require_active_compressor(
            parsed_policy,
            &hpwh_roster(),
            &actual(vec![OperatingMode::Standby.as_code(); ROWS]),
            &active_reference(),
            ROWS,
            "fixture-parsed",
        )
        .expect_err("a parsed [water_heater] section must reject standby-only runs");
        assert!(err.contains("HeatPumpWH steps"), "{err}");
    }

    #[test]
    fn omitted_water_heater_section_parses_as_none() {
        let config = parse_fixture_config("bldg_id = 1\n").expect("minimal config parses");
        assert!(config.water_heater.is_none());
    }

    #[test]
    fn water_heater_section_without_min_compressor_steps_fails_parse() {
        let err = parse_fixture_config("[water_heater]\nallow_backup_element = false\n")
            .expect_err("a [water_heater] section without min_compressor_steps must fail parse");
        assert!(err.contains("min_compressor_steps"), "{err}");
    }

    #[test]
    fn water_heater_section_rejects_unknown_fields() {
        for toml_text in [
            "[water_heater]\nmin_compressor_steps = 30\nrequire_active_compressor = false\n",
            "[water_heater]\nmin_compresor_steps = 30\n",
        ] {
            let err = parse_fixture_config(toml_text)
                .expect_err("unknown fields inside [water_heater] must fail closed");
            assert!(err.contains("unknown field"), "{err}");
        }
    }

    #[test]
    fn active_fixture_passes_and_reports_both_sides() {
        let observation = require_active_compressor(
            &policy(ROWS, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &active_reference(),
            ROWS,
            "fixture-active",
        )
        .expect("an all-compressor window with no takeover passes");

        assert_eq!(observation.actual_steps, ROWS);
        assert_eq!(observation.reference_steps, ROWS);
        assert_eq!(observation.total, ROWS);
    }

    #[test]
    fn standby_only_hares_fails_the_active_compressor_gate() {
        for standby in [OperatingMode::Off, OperatingMode::Standby] {
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(vec![standby.as_code(); ROWS]),
                &active_reference(),
                ROWS,
                "fixture-standby",
            )
            .expect_err("a standby-only HARES run must fail the active-compressor gate");
            assert!(err.contains("fixture-standby"), "{err}");
            assert!(err.contains("HeatPumpWH steps"), "{err}");
        }
    }

    #[test]
    fn hares_backup_takeover_fails_when_disallowed() {
        for backup in [OperatingMode::BackupElement, OperatingMode::HeatingHPAndER] {
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[(5, backup)])),
                &active_reference(),
                ROWS,
                "fixture-backup",
            )
            .expect_err("a backup takeover must fail when the policy disallows it");
            assert!(err.contains("fixture-backup"), "{err}");
            assert!(err.contains("allow_backup_element = false"), "{err}");
        }
    }

    #[test]
    fn backup_takeover_is_allowed_on_both_sides_when_the_policy_permits_it() {
        let mut reference = active_reference();
        let mut delivered = vec![Some(1500.0); ROWS];
        delivered[7] = Some(3000.0);
        reference.insert(OCHRE_HPWH_DELIVERED_COLUMN.to_string(), delivered);

        let observation = require_active_compressor(
            &policy(30, true),
            &hpwh_roster(),
            &actual(compressor_modes(&[(5, OperatingMode::BackupElement)])),
            &reference,
            ROWS,
            "fixture-permitted",
        )
        .expect("a permitted backup takeover does not fail either side's compressor gate");
        assert_eq!(observation.actual_steps, ROWS - 1);
        assert_eq!(observation.reference_steps, ROWS);
    }

    #[test]
    fn missing_hares_mode_column_fails_closed() {
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &option_frame(&[]),
            &active_reference(),
            ROWS,
            "fixture-no-mode",
        )
        .expect_err("a frame without the mode column must fail closed");
        assert!(err.contains("fixture-no-mode"), "{err}");
        assert!(err.contains(HPWH_MODE_COLUMN), "{err}");
        assert!(err.contains("side=actual"), "{err}");
    }

    #[test]
    fn ochre_all_zero_on_fraction_fails_the_active_compressor_gate() {
        let mut reference = active_reference();
        reference.insert(
            OCHRE_HPWH_ON_FRACTION_COLUMN.to_string(),
            vec![Some(0.0); ROWS],
        );
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &reference,
            ROWS,
            "fixture-idle-ref",
        )
        .expect_err("an all-zero OCHRE on-fraction must fail the active-compressor gate");
        assert!(err.contains("fixture-idle-ref"), "{err}");
        assert!(err.contains("OCHRE ran 0 heat-pump steps"), "{err}");
    }

    #[test]
    fn ochre_out_of_range_on_fraction_fails_closed() {
        for fraction in [-0.1, 1.1] {
            let mut reference = active_reference();
            reference.insert(
                OCHRE_HPWH_ON_FRACTION_COLUMN.to_string(),
                vec![Some(fraction); ROWS],
            );
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[])),
                &reference,
                ROWS,
                "fixture-range",
            )
            .expect_err("an out-of-range OCHRE on-fraction must fail closed");
            assert!(err.contains("outside [0.0, 1.0]"), "{err}");
        }
    }

    #[test]
    fn ochre_missing_and_null_on_fraction_fail_closed() {
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &option_frame(&[]),
            ROWS,
            "fixture-no-ref",
        )
        .expect_err("a reference without the on-fraction column must fail closed");
        assert!(err.contains("fixture-no-ref"), "{err}");
        assert!(err.contains(OCHRE_HPWH_ON_FRACTION_COLUMN), "{err}");
        assert!(err.contains("side=reference"), "{err}");

        let mut nulled = vec![Some(1.0); ROWS];
        nulled[9] = None;
        let mut reference = active_reference();
        reference.insert(OCHRE_HPWH_ON_FRACTION_COLUMN.to_string(), nulled);
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &reference,
            ROWS,
            "fixture-null-ref",
        )
        .expect_err("a null OCHRE on-fraction cell must fail closed");
        assert!(err.contains("row 9 is null"), "{err}");
    }

    #[test]
    fn ochre_missing_backup_gate_columns_fail_closed() {
        for column in [OCHRE_HPWH_MAX_CAPACITY_COLUMN, OCHRE_HPWH_DELIVERED_COLUMN] {
            let mut reference = active_reference();
            reference.remove(column);
            let err = require_active_compressor(
                &policy(30, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[])),
                &reference,
                ROWS,
                "fixture-incomplete-ref",
            )
            .expect_err("the no-backup gate must require both capacity and delivered heat");
            assert!(err.contains(column), "{err}");
            assert!(err.contains("side=reference"), "{err}");
        }
    }

    #[test]
    fn ochre_backup_takeover_above_capacity_fails_when_disallowed() {
        let mut reference = active_reference();
        let mut delivered = vec![Some(1500.0); ROWS];
        delivered[7] = Some(3000.0);
        reference.insert(OCHRE_HPWH_DELIVERED_COLUMN.to_string(), delivered);
        let err = require_active_compressor(
            &policy(30, false),
            &hpwh_roster(),
            &actual(compressor_modes(&[])),
            &reference,
            ROWS,
            "fixture-ref-backup",
        )
        .expect_err("OCHRE delivering above compressor capacity must fail closed");
        assert!(err.contains("fixture-ref-backup"), "{err}");
        assert!(err.contains("allow_backup_element = false"), "{err}");
        assert!(err.contains("row 7"), "{err}");
    }

    #[test]
    fn invalid_water_heater_rosters_fail_authoring() {
        let gas_only = vec![ReconciledInstance {
            name: "Gas Water Heater".to_string(),
            end_use: EndUse::WATER_HEATING,
            fuel: FuelType::Gas,
            is_hp_heater: false,
        }];
        let mut duplicate_hpwh = hpwh_roster();
        duplicate_hpwh.extend(hpwh_roster());
        for roster in [gas_only, duplicate_hpwh] {
            let err = require_active_compressor(
                &policy(30, false),
                &roster,
                &actual(compressor_modes(&[])),
                &active_reference(),
                ROWS,
                "fixture-invalid-roster",
            )
            .expect_err("a fixture without exactly one Heat Pump Water Heater must fail authoring");
            assert!(err.contains("fixture-invalid-roster"), "{err}");
            assert!(err.contains("exactly one"), "{err}");
        }
    }

    #[test]
    fn invalid_min_compressor_steps_fail_authoring() {
        for min_steps in [0, ROWS + 1] {
            let err = require_active_compressor(
                &policy(min_steps, false),
                &hpwh_roster(),
                &actual(compressor_modes(&[])),
                &active_reference(),
                ROWS,
                "fixture-bad-min",
            )
            .expect_err("a zero or oversized min_compressor_steps must fail authoring");
            assert!(err.contains("fixture-bad-min"), "{err}");
            assert!(err.contains("min_compressor_steps"), "{err}");
        }
    }
}
