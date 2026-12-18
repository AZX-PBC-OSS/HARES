//! Behavioral tests for ASHP defrost derating, continuous/discrete resistive
//! defrost metering, power/voltage/curtailment response, non-ideal preview vs
//! commit agreement, and fine-vs-coarse timed defrost convergence.

use super::*;
use crate::hvac::heat_pump::defrost::{DefrostControl, DefrostCycleState, DefrostStrategy};
use crate::hvac::heat_pump::heater::defrost_availability::HpCurveSelection;

/// Build an ideal-mode ASHP heater config using the shared typed builder.
fn ideal_heater_config(mutate: impl FnOnce(&mut HeatPumpHeaterConfig)) -> EquipmentConfig {
    let mut cfg = heater_config_with(mutate);
    cfg.test_extras_mut()
        .insert("use_ideal_capacity".to_string(), true.into());
    cfg
}

/// Build a single-zone thermal port slot for stepping a heater.
fn thermal_ports() -> PortSlots {
    PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    }
}

/// Frost loss reduces the ideal compressor's available capacity below the
/// request, so the backup element fires to fill the residual. Without the
/// derate the request sits under the rated capacity and the element stays
/// off.
#[test]
fn ideal_mode_frost_triggers_backup_when_available_capacity_drops_below_the_request() {
    const REQUEST_W: f64 = 5_900.0;

    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(0.0);
        typed.er_lockout_temp_c = Some(10.0);
        typed.er_setpoint_offset_c = Some(3.0);
    });

    // Frost conditions: OAT 0 C with humidity, so the defrost derate applies.
    let frost = env(18.0, 0.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &frost).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(
        eq.update_control(&frost),
        OperatingMode::HeatingHPAndER,
        "frost must drop the compressor capacity below the request and call for backup"
    );
    let mut ports = thermal_ports();
    eq.step(&frost, Duration::from_secs(900), &mut ports)
        .unwrap();

    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    assert!(
        hp_w < REQUEST_W,
        "the defrost derate must bound the compressor below the request, got {hp_w:.1} W"
    );
    assert!(
        er_w > 0.0,
        "the residual must reach the backup, got {er_w:.1} W"
    );
    assert!(
        (hp_w + er_w - REQUEST_W).abs() < 1.0,
        "compressor plus backup must land on the {REQUEST_W:.0} W request, got {:.1} W",
        hp_w + er_w
    );

    // Above the defrost threshold the request sits under the rated capacity,
    // so the compressor alone serves it and the element stays off.
    let mild = env(18.0, 8.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &mild).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(
        eq.update_control(&mild),
        OperatingMode::HeatingHP,
        "with no frost the compressor must cover the request alone"
    );
    let mut ports = thermal_ports();
    eq.step(&mild, Duration::from_secs(900), &mut ports)
        .unwrap();
    assert_eq!(
        eq.telemetry().get(tk::ER_CAPACITY_W),
        Some(0.0),
        "no backup with the compressor covering the request"
    );
}

/// The pure availability preview includes the committing step's cold-start
/// degradation, so a request above degraded capacity calls for backup at once.
#[test]
fn ideal_mode_cold_start_availability_triggers_backup_across_preview_and_commit() {
    let mut cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(10_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(0.0);
        typed.er_lockout_temp_c = Some(100.0);
    });
    cfg.test_extras_mut()
        .insert("startup_cd".to_string(), 0.25.into());
    let environment = env(18.0, 8.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.prepare_control(&environment);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();

    assert!(eq.preview_hvac_call(&environment));
    assert!(eq.ideal_capacity_has_delivery(&environment, 21.0, 5_000.0));
    assert_eq!(
        eq.update_control(&environment),
        OperatingMode::HeatingHPAndER
    );
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    assert!(hp_w < 5_000.0, "cold start must degrade the coil");
    assert!(er_w > 0.0, "backup must fill the cold-start residual");
    assert!(
        (hp_w + er_w - 5_000.0).abs() < 1e-6,
        "compressor plus backup must meet the request, got {hp_w} + {er_w} W"
    );
}

/// Startup degradation and the external capacity ceiling compose by
/// minimum on a non-variable unit, not by multiplication. The delivery
/// predicate must not shed backup that the committing power limit keeps.
#[test]
fn ideal_mode_cold_start_and_capacity_limit_share_the_commit_backup_residual() {
    let mut cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(10_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(0.0);
        typed.er_lockout_temp_c = Some(100.0);
    });
    cfg.test_extras_mut()
        .insert("startup_cd".to_string(), 0.25.into());
    let environment = env(18.0, 8.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 2_600.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
        .unwrap();
    eq.prepare_control(&environment);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_000.0,
        degraded: false,
    })
    .unwrap();

    assert!(
        !eq.preview_hvac_call(&environment),
        "the real residual exceeds the power limit and must suppress preview delivery"
    );
    assert!(!eq.ideal_capacity_has_delivery(&environment, 21.0, 4_000.0));
    assert_eq!(
        eq.update_control(&environment),
        OperatingMode::HeatingHPAndER
    );
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    let er_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    assert_eq!(hp_w, 0.0, "the compressor is fully curtailed");
    assert_eq!(er_w, 0.0, "the power limit must shed the backup residual");
    assert_eq!(electric_w(&eq), 0.0);
}

/// The delivery predicate prices backup with the same part-load fan heat
/// as the committing residual when an external ceiling clips the coil.
#[test]
fn ideal_mode_capacity_limited_delivery_uses_part_load_fan_heat() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(300.0);
        typed.er_lockout_temp_c = Some(100.0);
    });
    let environment = env(18.0, 8.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.5 })
        .unwrap();
    eq.apply_control(&ControlSignal::PowerLimit {
        max_power_w: 1_250.0,
        ramp_rate_w_per_s: None,
    })
    .unwrap();
    eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
        .unwrap();
    eq.prepare_control(&environment);
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 4_500.0,
        degraded: false,
    })
    .unwrap();

    assert!(!eq.preview_hvac_call(&environment));
    assert!(!eq.ideal_capacity_has_delivery(&environment, 21.0, 4_500.0));
    assert_eq!(
        eq.update_control(&environment),
        OperatingMode::HeatingHPAndER
    );
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(0.0));
    assert_eq!(electric_w(&eq), 0.0);
}

/// Ideal-mode OnDemand defrost applies EnergyPlus's input-power multiplier
/// `0.954 * (1 - time_fraction)` (DXCoils.cc:11338), not OCHRE's
/// `0.954 / 0.875` cycling ratio. EnergyPlus computes compressor draw from
/// pre-defrost capacity and runtime; the capacity derate bounds delivered
/// heat separately rather than reducing the power base a second time.
#[test]
fn ideal_mode_on_demand_defrost_uses_the_energyplus_input_power_multiplier() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });

    let environment = env(18.0, 0.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&environment);
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(900), &mut ports)
        .unwrap();

    let tel = eq.telemetry();
    let tf = tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0);
    assert!(tf > 0.0, "defrost must be active at 0 C with humidity");
    let plr = tel.get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
    let extra_w = tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
    let electric_w = electric_w(&eq);
    let eir_ratio = tel.get(tk::EIR_RATIO).unwrap_or(0.0);
    let pre_defrost_capacity_w = 6_000.0 * plr;
    let pre_defrost_electric_w = pre_defrost_capacity_w * 0.33 * eir_ratio;
    let energyplus_multiplier = (0.954 * (1.0 - tf)).clamp(0.0, 1.0);
    let expected_w = pre_defrost_electric_w * energyplus_multiplier + extra_w;
    assert!(
        (electric_w - expected_w).abs() < 1e-6,
        "ideal defrost electric draw must follow the EnergyPlus input-power \
         multiplier: got {electric_w:.6} W, expected {expected_w:.6} W"
    );
    // OCHRE's cycling multiplier exceeds 1.0; the EnergyPlus form stays below it.
    let ochre_w = pre_defrost_electric_w * (0.954 / 0.875) + extra_w;
    assert!(
        electric_w < ochre_w,
        "the EnergyPlus multiplier ({energyplus_multiplier:.4}) must draw less than \
         OCHRE's {:.4}, got {electric_w:.6} W vs {ochre_w:.6} W",
        0.954 / 0.875
    );
}

/// The published defrost draw is the served compressor component, so it
/// follows the same duty-cycle curtailment as the total electric draw.
#[test]
fn ideal_mode_defrost_power_telemetry_tracks_duty_cycle() {
    for on_fraction in [0.0, 0.5] {
        let cfg = ideal_heater_config(|typed| {
            typed.common.heating_capacity_w = Some(6_000.0);
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
        });

        let environment = env(18.0, 0.0, 0.004);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::DutyCycle {
            on_fraction,
            period_s: None,
            component: None,
        })
        .unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = thermal_ports();
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();

        let tel = eq.telemetry();
        let tf = tel.get(tk::DEFROST_TIME_FRACTION).unwrap_or(0.0);
        let plr = tel.get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
        let plf = tel.get(tk::PART_LOAD_FACTOR).unwrap_or(1.0);
        let rtf = if plf > 0.0 {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let expected_extra_w = 0.1528 * (6_000.0 / 1.01667) * tf * rtf * on_fraction;
        let extra_w = tel.get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
        assert!(
            (extra_w - expected_extra_w).abs() < 1e-6,
            "duty cycle {on_fraction}: defrost telemetry must be the served draw, \
             got {extra_w:.6} W, expected {expected_extra_w:.6} W"
        );

        let eir_ratio = tel.get(tk::EIR_RATIO).unwrap_or(0.0);
        let expected_electric_w =
            6_000.0 * plr * 0.33 * eir_ratio * (0.954 * (1.0 - tf)) * on_fraction
                + expected_extra_w;
        let electric_w = electric_w(&eq);
        assert!(
            (electric_w - expected_electric_w).abs() < 1e-6,
            "duty cycle {on_fraction}: total draw {electric_w:.6} W must equal \
             the curtailed compressor plus defrost {expected_electric_w:.6} W"
        );
    }
}

/// A power limit scales the defrost component with the compressor instead
/// of leaving telemetry at its uncapped value.
#[test]
fn ideal_mode_defrost_power_telemetry_tracks_power_limit() {
    fn run(power_limit_w: Option<f64>) -> (f64, f64) {
        let cfg = ideal_heater_config(|typed| {
            typed.common.heating_capacity_w = Some(6_000.0);
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
        });

        let environment = env(18.0, 0.0, 0.004);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        if let Some(max_power_w) = power_limit_w {
            eq.apply_control(&ControlSignal::PowerLimit {
                max_power_w,
                ramp_rate_w_per_s: None,
            })
            .unwrap();
        }
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = thermal_ports();
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();
        (
            electric_w(&eq),
            eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
        )
    }

    let (uncapped_electric_w, uncapped_extra_w) = run(None);
    assert!(uncapped_electric_w > 1_000.0 && uncapped_extra_w > 0.0);
    let (capped_electric_w, capped_extra_w) = run(Some(1_000.0));
    let expected_extra_w = uncapped_extra_w * 1_000.0 / uncapped_electric_w;
    assert!((capped_electric_w - 1_000.0).abs() < 1e-6);
    assert!(
        (capped_extra_w - expected_extra_w).abs() < 1e-6,
        "the capped defrost draw must scale with the compressor: got \
         {capped_extra_w:.6} W, expected {expected_extra_w:.6} W"
    );
}

/// The defrost component follows the compressor motor's voltage response
/// rather than staying at its reference-voltage value.
#[test]
fn ideal_mode_defrost_power_telemetry_tracks_voltage_response() {
    fn run(voltage_pu: f64) -> (f64, f64) {
        let cfg = ideal_heater_config(|typed| {
            typed.common.heating_capacity_w = Some(6_000.0);
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
        });

        let mut environment = env(18.0, 0.0, 0.004);
        environment.grid.voltage_pu = voltage_pu;
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 5_000.0,
            degraded: false,
        })
        .unwrap();
        eq.update_control(&environment);
        let mut ports = thermal_ports();
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();
        (
            electric_w(&eq),
            eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
        )
    }

    let (reference_electric_w, reference_extra_w) = run(1.0);
    let (sag_electric_w, sag_extra_w) = run(0.8);
    assert!(reference_electric_w > 0.0 && reference_extra_w > 0.0);
    assert!(sag_electric_w > 0.0 && sag_electric_w != reference_electric_w);
    let expected_extra_w = reference_extra_w * sag_electric_w / reference_electric_w;
    assert!(
        (sag_extra_w - expected_extra_w).abs() < 1e-6,
        "the defrost draw must follow the motor's voltage response: got \
         {sag_extra_w:.6} W, expected {expected_extra_w:.6} W"
    );
}

/// Continuous resistive-defrost power and zone heat follow the element's
/// resistive voltage response (not the compressor motor's response) in both
/// `Timed` and `OnDemand` control modes.
#[test]
fn continuous_resistive_defrost_follows_resistive_voltage_response() {
    for control in [DefrostControl::Timed, DefrostControl::OnDemand] {
        for use_ideal in [false, true] {
            fn run(
                control: DefrostControl,
                voltage_pu: f64,
                zone_fraction: f64,
                use_ideal: bool,
            ) -> (f64, f64, f64, f64, f64, f64, f64) {
                let mut cfg = heater_config_with(|typed| {
                    typed.common.heating_capacity_w = Some(6_000.0);
                    typed.common.backup_capacity_w = Some(0.0);
                    typed.common.fan_power_w = Some(0.0);
                    typed.heating_shr = Some(0.95);
                    typed.defrost.control = control;
                    typed.defrost.strategy = DefrostStrategy::Resistive;
                    typed.defrost.defrost_discrete_cycle = false;
                    typed.defrost.resistive_defrost_capacity_w = 1_000.0;
                    typed.defrost.resistive_defrost_zone_fraction = zone_fraction;
                });
                if use_ideal {
                    cfg.test_extras_mut()
                        .insert("use_ideal_capacity".to_string(), true.into());
                }

                let mut environment = env(18.0, -5.0, 0.005);
                environment.grid.voltage_pu = voltage_pu;
                let mut eq = ASHPHeater::new(cfg.clone());
                eq.init(&cfg, &environment).unwrap();
                eq.apply_control(&ControlSignal::IdealCapacity {
                    capacity_w: 5_000.0,
                    degraded: false,
                })
                .unwrap();
                eq.update_control(&environment);
                let mut ports = thermal_ports();
                eq.step(&environment, Duration::from_secs(900), &mut ports)
                    .unwrap();
                (
                    eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0),
                    eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0),
                    eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0),
                    electric_w(&eq),
                    compressor_w(&eq),
                    eq.core_output().performance.cop.unwrap_or(0.0),
                    eq.telemetry().get(tk::HEATING_LATENT_W).unwrap_or(0.0),
                )
            }

            let (
                reference_extra_w,
                reference_without_zone_w,
                reference_coil_without_zone_w,
                reference_electric_w,
                reference_compressor_w,
                reference_cop,
                reference_latent_w,
            ) = run(control, 1.0, 0.0, use_ideal);
            let (
                _,
                reference_with_zone_w,
                reference_coil_with_zone_w,
                _,
                _,
                reference_zone_cop,
                reference_zone_latent_w,
            ) = run(control, 1.0, 0.5, use_ideal);
            let (
                sag_extra_w,
                sag_without_zone_w,
                sag_coil_without_zone_w,
                sag_electric_w,
                sag_compressor_w,
                sag_cop,
                sag_latent_w,
            ) = run(control, 0.8, 0.0, use_ideal);
            let (_, sag_with_zone_w, sag_coil_with_zone_w, _, _, sag_zone_cop, sag_zone_latent_w) =
                run(control, 0.8, 0.5, use_ideal);
            let reference_zone_heat_w = reference_with_zone_w - reference_without_zone_w;
            let sag_zone_heat_w = sag_with_zone_w - sag_without_zone_w;

            assert!(
                reference_extra_w > 0.0 && reference_zone_heat_w > 0.0,
                "{control:?} ideal={use_ideal}: element draw and zone heat must be positive"
            );
            assert!(
                reference_coil_without_zone_w == reference_coil_with_zone_w
                    && sag_coil_without_zone_w == sag_coil_with_zone_w,
                "{control:?}: resistive-defrost heat must not be reported as compressor-coil capacity"
            );
            assert!(
                (sag_extra_w - reference_extra_w * 0.8_f64 * 0.8).abs() < 1e-6,
                "{control:?}: resistive-defrost draw must follow V^2: got {sag_extra_w:.6} W, \
                 expected {:.6} W",
                reference_extra_w * 0.8_f64 * 0.8
            );
            assert!(
                (sag_zone_heat_w - reference_zone_heat_w * 0.8_f64 * 0.8).abs() < 1e-6,
                "{control:?}: resistive-defrost zone heat must follow its element draw: got \
                 {sag_zone_heat_w:.6} W, expected {:.6} W",
                reference_zone_heat_w * 0.8_f64 * 0.8
            );
            assert!(
                (reference_cop - reference_zone_cop).abs() < 1e-9
                    && (sag_cop - sag_zone_cop).abs() < 1e-9,
                "{control:?}: resistive-defrost zone heat must not enter compressor-only COP \
                 (ideal={use_ideal}): reference {reference_cop} vs {reference_zone_cop}, \
                 sag {sag_cop} vs {sag_zone_cop}"
            );
            assert!(
                [
                    reference_latent_w,
                    reference_zone_latent_w,
                    sag_latent_w,
                    sag_zone_latent_w
                ]
                .into_iter()
                .all(|latent_w| latent_w == 0.0),
                "{control:?}: resistive defrost must not create reverse-cycle latent recovery \
                 (ideal={use_ideal})"
            );
            for (electric_w, compressor_w, extra_w) in [
                (
                    reference_electric_w,
                    reference_compressor_w,
                    reference_extra_w,
                ),
                (sag_electric_w, sag_compressor_w, sag_extra_w),
            ] {
                assert!(
                    (electric_w - compressor_w - extra_w).abs() < 1e-6,
                    "{control:?}: the resistive element is not compressor input (ideal={use_ideal}): \
                     total {electric_w:.6} W, compressor {compressor_w:.6} W, \
                     defrost element {extra_w:.6} W"
                );
            }
        }
    }
}

/// The continuous resistive element's nominal draw includes the same load
/// curtailment as its metered draw at reference voltage.
#[test]
fn continuous_resistive_defrost_nominal_draw_follows_load_curtailment() {
    for control in [DefrostControl::Timed, DefrostControl::OnDemand] {
        let cfg = heater_config_with(|typed| {
            typed.common.heating_capacity_w = Some(6_000.0);
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = control;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        });
        let environment = env(18.0, -5.0, 0.005);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();
        let mut ports = thermal_ports();
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();

        let electric_w = electric_w(&eq);
        let nominal_w = eq.nominal_electric_draw_w().unwrap_or(0.0);
        assert!(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0) > 0.0);
        assert!(
            (nominal_w - electric_w).abs() < 1e-6,
            "{control:?}: reference-voltage nominal draw must include load curtailment: \
             nominal={nominal_w:.6} W, metered={electric_w:.6} W"
        );
    }
}

/// Step an ideal request through continuous resistive defrost with enough
/// backup available to expose how the request is allocated.
fn continuous_resistive_ideal_step(
    control: DefrostControl,
    request_w: f64,
) -> (OperatingMode, ASHPHeater) {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.fan_power_w = Some(0.0);
        typed.er_lockout_temp_c = Some(100.0);
        typed.defrost.control = control;
        typed.defrost.strategy = DefrostStrategy::Resistive;
        typed.defrost.defrost_discrete_cycle = false;
        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        typed.defrost.resistive_defrost_zone_fraction = 0.5;
    });

    let environment = env(18.0, -5.0, 0.005);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: request_w,
        degraded: false,
    })
    .unwrap();

    let mode = eq.update_control(&environment);
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(900), &mut ports)
        .unwrap();
    (mode, eq)
}

/// Continuous resistive-defrost heat counts toward the request before
/// staging decides to energize backup.
#[test]
fn continuous_resistive_defrost_heat_suppresses_unneeded_backup_call() {
    let (mode, eq) = continuous_resistive_ideal_step(DefrostControl::Timed, 3_050.0);
    assert_eq!(
        mode,
        OperatingMode::HeatingHP,
        "the coil plus resistive-defrost heat must cover the request without an ER call: \
         hp={} W, defrost_q={} W, er={} W",
        eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0),
        eq.telemetry().get(tk::DEFROST_Q_W).unwrap_or(0.0),
        eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0),
    );
    // The element's zone share scales with the solved compressor runtime
    // fraction (`PLR / PLF`), so it reports just below its full 29 W while
    // still covering the coil's shortfall.
    let hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    let element_share_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
    assert!(
        element_share_w > 0.0 && element_share_w < 29.0,
        "the continuous element's runtime-scaled zone share must be present and below \
         its full 29 W: got {element_share_w} W"
    );
    assert!(
        hp_w < 3_050.0,
        "the coil alone must fall short of the request so the element's share matters: \
         hp={hp_w} W"
    );
    assert_eq!(backup_er_w(&eq), 0.0);
}

/// The compressor and resistive element together close an attainable
/// fan-free ideal request in both `Timed` and `OnDemand` control modes
/// instead of each delivering against the full request.
#[test]
fn continuous_resistive_defrost_does_not_overshoot_ideal_request() {
    for control in [DefrostControl::Timed, DefrostControl::OnDemand] {
        for request_w in [1_000.0, 3_050.0] {
            let (mode, eq) = continuous_resistive_ideal_step(control, request_w);
            assert_eq!(
                mode,
                OperatingMode::HeatingHP,
                "{control:?}: fixture needs no backup"
            );
            let delivered_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0)
                + eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
            assert!(
                (delivered_w - request_w).abs() < 1e-6,
                "{control:?}: coil plus resistive-defrost heat must meet rather than overshoot \
                 the ideal request: delivered={delivered_w:.6} W, expected={request_w:.6} W"
            );
            if request_w == 1_000.0 {
                assert!(
                    eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap_or(1.0) < 0.9,
                    "{control:?}: the low request must exercise part-load degradation"
                );
            }
        }
    }
}

/// A zero coil ceiling must not make the element allocation count phantom
/// compressor heat from the legacy denominator floor.
#[test]
fn continuous_resistive_defrost_zero_coil_closes_an_element_only_request() {
    for control in [DefrostControl::Timed, DefrostControl::OnDemand] {
        let cfg = ideal_heater_config(|typed| {
            typed.common.heating_capacity_w = Some(6_000.0);
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = control;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_discrete_cycle = false;
            typed.defrost.capacity_reduction_factor = 0.0;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.5;
        });

        let environment = env(18.0, 0.0, 0.004);
        let mut eq = ASHPHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 10.0,
            degraded: false,
        })
        .unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::HeatingHP);
        let mut ports = thermal_ports();
        eq.step(&environment, Duration::from_secs(900), &mut ports)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
        let element_heat_w = eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0);
        assert!(
            (element_heat_w - 10.0).abs() < 1e-6,
            "{control:?}: the element alone must close the attainable request without phantom \
             coil heat: delivered={element_heat_w:.6} W, expected=10.000000 W"
        );
    }
}

/// Discrete accumulating operation delivers no resistive-defrost event heat
/// or draw; only the later Defrosting phase delivers the element's output.
#[test]
fn discrete_accumulating_resistive_defrost_does_not_deliver_event_heat() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.fan_power_w = Some(0.0);
        typed.er_lockout_temp_c = Some(100.0);
        typed.defrost.control = DefrostControl::Timed;
        typed.defrost.strategy = DefrostStrategy::Resistive;
        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        typed.defrost.resistive_defrost_zone_fraction = 0.5;
    });

    let environment = env(18.0, -5.0, 0.005);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    // At -5 C, w = 0.005 the de-averaged Timed accumulating multiplier is
    // ~0.5382 (~3229 W on a 6 kW coil). Request 3300 W so the coil alone
    // falls short while a phantom event credit would have hidden the shortfall.
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 3_300.0,
        degraded: false,
    })
    .unwrap();

    let mode = eq.update_control(&environment);
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();

    assert_eq!(eq.telemetry().get(tk::DEFROST_CYCLE_STATE), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
    assert_eq!(
        mode,
        OperatingMode::HeatingHPAndER,
        "accumulating frost must not count the later event's heat toward backup staging"
    );
    assert!(
        eq.telemetry().get(tk::ER_CAPACITY_W).unwrap_or(0.0) > 0.0,
        "backup must fill the small coil residual without phantom defrost heat"
    );
}

/// A zero external capacity ceiling stops the compressor and its defrost
/// draw rather than merely zeroing delivered coil heat.
#[test]
fn ideal_mode_zero_capacity_limit_suppresses_defrost_power() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });

    let environment = env(18.0, 0.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&environment);
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(900), &mut ports)
        .unwrap();

    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
    assert_eq!(electric_w(&eq), 0.0);
}

/// A zero external capacity ceiling also suppresses a single-stage unit's
/// discrete resistive-defrost event; the backup element carries the request.
#[test]
fn ideal_mode_zero_capacity_limit_suppresses_discrete_resistive_defrost() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(0.0);
        typed.defrost.control = DefrostControl::OnDemand;
        typed.defrost.strategy = DefrostStrategy::Resistive;
        typed.defrost.defrost_discrete_cycle = true;
        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        typed.defrost.resistive_defrost_zone_fraction = 1.0;
    });

    let environment = env(18.0, 0.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.0 })
        .unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 500.0,
        degraded: false,
    })
    .unwrap();

    assert_eq!(eq.update_control(&environment), OperatingMode::HeatingER);
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();

    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(500.0));
    assert_eq!(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
}

/// A zero curve-corrected capacity can leave the compressor call latched for
/// fan heat, but it provides no power basis for a discrete defrost event.
#[test]
fn ideal_mode_zero_curve_capacity_suppresses_discrete_resistive_defrost() {
    let mut cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(8_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(200.0);
        typed.hp_lockout_temp_c = Some(-50.0);
        typed.defrost.control = DefrostControl::OnDemand;
        typed.defrost.strategy = DefrostStrategy::Resistive;
        typed.defrost.defrost_discrete_cycle = true;
        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        typed.defrost.resistive_defrost_zone_fraction = 1.0;
    });
    let curves = [
        [0.6, 0.0, 0.0, 0.05, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ];
    cfg.test_extras_mut().insert(
        "biquadratic_coeffs".to_string(),
        serde_json::to_string(&curves)
            .expect("cold-condition curves serialize")
            .into(),
    );

    let environment = env(18.0, -20.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 500.0,
        degraded: false,
    })
    .unwrap();

    assert_eq!(
        eq.update_control(&environment),
        OperatingMode::HeatingHPAndER
    );
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();

    assert_eq!(eq.telemetry().get(tk::HP_CAPACITY_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::FAN_KW), Some(200.0));
    assert_eq!(eq.telemetry().get(tk::ER_CAPACITY_W), Some(300.0));
    assert_eq!(eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
    assert_eq!(eq.telemetry().get(tk::THERMAL_OUTPUT_W), Some(500.0));
}

/// Discrete Accumulating operation applies the bare 0.954 power multiplier
/// to pre-defrost compressor capacity while the frost derate bounds heat.
#[test]
fn ideal_mode_discrete_accumulating_power_uses_pre_defrost_capacity() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });

    let environment = env(18.0, 0.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&environment);
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();

    let tel = eq.telemetry();
    assert_eq!(tel.get(tk::DEFROST_CYCLE_STATE), Some(0.0));
    assert_eq!(tel.get(tk::DEFROST_EXTRA_POWER_W), Some(0.0));
    let plr = tel.get(tk::PART_LOAD_RATIO).unwrap_or(0.0);
    let eir_ratio = tel.get(tk::EIR_RATIO).unwrap_or(0.0);
    let expected_w = 6_000.0 * plr * 0.33 * eir_ratio * 0.954;
    let electric_w = electric_w(&eq);
    assert!(
        (electric_w - expected_w).abs() < 1e-6,
        "discrete Accumulating draw must use pre-defrost capacity: \
         got {electric_w:.6} W, expected {expected_w:.6} W"
    );
}

/// A resolved HP-and-ER step whose ER residual collapses to zero reports
/// `HeatingHP`, not `HeatingHPAndER`, before the idle resolution.
#[test]
fn ideal_mode_zero_backup_residual_canonicalizes_to_heating_hp() {
    const REQUEST_W: f64 = 6_100.0;

    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(4_000.0);
        typed.common.backup_eir = Some(1.0);
        typed.common.fan_power_w = Some(300.0);
        typed.er_lockout_temp_c = Some(10.0);
        typed.er_setpoint_offset_c = Some(3.0);
    });

    let environment = env(18.0, 8.0, 0.004);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: REQUEST_W,
        degraded: false,
    })
    .unwrap();
    assert_eq!(
        eq.update_control(&environment),
        OperatingMode::HeatingHPAndER,
        "the request above the compressor rating calls for backup"
    );
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(900), &mut ports)
        .unwrap();

    assert_eq!(
        eq.telemetry().get(tk::ER_CAPACITY_W),
        Some(0.0),
        "fan heat covers the residual, so the element delivers nothing"
    );
    assert_eq!(
        eq.core_output().state.operating_mode,
        Some(OperatingMode::HeatingHP),
        "a zero-residual HP-and-ER step must canonicalize to HeatingHP"
    );
}

/// A discrete reverse-cycle defrost event zeroes the ideal compressor's
/// delivered capacity and meters the concentrated event draw. The
/// post-defrost capacity collapse must not also zero the event power.
#[test]
fn ideal_mode_discrete_defrost_event_meters_its_draw() {
    let cfg = ideal_heater_config(|typed| {
        typed.common.heating_capacity_w = Some(6_000.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
    });

    let environment = env(18.0, -5.0, 0.005);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &environment).unwrap();
    eq.apply_control(&ControlSignal::IdealCapacity {
        capacity_w: 5_000.0,
        degraded: false,
    })
    .unwrap();
    eq.update_control(&environment);
    // Force the discrete event so the step resolves it.
    eq.core.defrost_cycle_tracker.state = DefrostCycleState::Defrosting;
    eq.core.defrost_cycle_tracker.defrost_elapsed_s = 0.0;
    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();

    assert_eq!(
        eq.telemetry().get(tk::HP_CAPACITY_W),
        Some(0.0),
        "reverse-cycle defrost must zero the coil output"
    );
    let event_extra = eq.telemetry().get(tk::DEFROST_EXTRA_POWER_W).unwrap_or(0.0);
    assert!(
        event_extra > 0.0,
        "the discrete event must meter its draw, got {event_extra}"
    );
}

/// Resistive-defrost zone heat is not ground-source coil extraction.
#[test]
fn gshp_resistive_defrost_zone_heat_does_not_change_ground_load() {
    let run = |zone_fraction: f64| -> f64 {
        let mut typed = gshp_typed_config();
        typed.common.fan_power_w = Some(0.0);
        typed.defrost.control = DefrostControl::Timed;
        typed.defrost.strategy = DefrostStrategy::Resistive;
        typed.defrost.defrost_discrete_cycle = false;
        typed.defrost.resistive_defrost_capacity_w = 1_000.0;
        typed.defrost.resistive_defrost_zone_fraction = zone_fraction;
        let cfg = EquipmentConfig::from_typed(
            "gshp_resistive_defrost".to_string(),
            "GSHP Heater".to_string(),
            typed,
        )
        .unwrap();
        let environment = env(18.0, -5.0, 0.005);
        let mut eq = GshpHeater::new(cfg.clone());
        eq.init(&cfg, &environment).unwrap();
        eq.update_control(&environment);
        let mut ports = thermal_ports();
        eq.step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        if zone_fraction > 0.0 {
            assert!(eq.telemetry().get(tk::DEFROST_Q_W).unwrap_or(0.0) < 0.0);
        }
        eq.core.source_temp.compute(&environment)
    };

    assert_eq!(run(0.0), run(0.5));
}

/// Non-ideal availability preview (`hp_available_operating_point`) must apply
/// startup, part-load ratio, and the pre-defrost external ceiling BEFORE
/// applying the defrost capacity multiplier and melt term, matching
/// `compute_step` identically.
#[test]
fn non_ideal_available_operating_point_matches_commit_capacity_under_defrost() {
    let cfg = heater_config_with(|typed| {
        typed.common.heating_capacity_w = Some(8_000.0);
        typed.common.backup_capacity_w = Some(0.0);
        typed.common.fan_power_w = Some(0.0);
        typed.defrost.control = DefrostControl::OnDemand;
        typed.defrost.strategy = DefrostStrategy::ReverseCycle;
        typed.defrost.defrost_discrete_cycle = false;
    });

    // Start the thermostat heating at 18 C, then evaluate inside the active
    // deadband (20.8 C vs 21.0 C setpoint, 1.0 C deadband) at dt = 60 s
    // (non-ideal cycling mode) where cycling duty is strictly between 0 and 1
    // so pre-defrost vs post-defrost ordering of q_defrost_w and
    // max_capacity_fraction produces distinct numbers.
    let mut cold_env = env(18.0, -5.0, 0.004);
    cold_env.time_res = chrono::Duration::seconds(60);
    let mut environment = env(20.8, -5.0, 0.004);
    environment.time_res = chrono::Duration::seconds(60);
    let mut eq = ASHPHeater::new(cfg.clone());
    eq.init(&cfg, &cold_env).unwrap();
    eq.apply_control(&ControlSignal::MaxCapacityFraction { fraction: 0.7 })
        .unwrap();
    assert_eq!(eq.update_control(&cold_env), OperatingMode::HeatingHP);
    assert_eq!(eq.update_control(&environment), OperatingMode::HeatingHP);
    assert!(!eq.core.use_ideal, "precondition: non-ideal mode");
    let duty = eq.core.hvac.runtime.duty_cycle;
    assert!(
        duty > 0.0 && duty < 1.0,
        "precondition: partial cycling duty, got {duty}"
    );

    let speed_index = eq.core.hvac.runtime.last_speed_index;
    let speed_frac = eq.core.hvac.runtime.last_speed_frac;
    let curve_capacity_w =
        eq.core
            .stage_curve_corrected_capacity_w(&environment, 20.8, speed_index, speed_frac);
    let stage_capacity_w = eq.core.stage_nominal_capacity_w(speed_index, speed_frac);

    let preview = eq.core.hp_available_operating_point(
        &environment,
        HpCurveSelection {
            curve_capacity_w,
            stage_capacity_w,
            speed_index,
            speed_frac,
            zone_temp_c: 20.8,
            selected_plr: Some(duty),
            discrete_ideal_bracket: false,
        },
        None,
    );

    let mut ports = thermal_ports();
    eq.step(&environment, Duration::from_secs(60), &mut ports)
        .unwrap();
    let committed_hp_w = eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    assert!(committed_hp_w > 0.0);
    assert!(
        (preview.capacity_w - committed_hp_w).abs() < 1e-9,
        "non-ideal preview capacity ({:.9} W) must match committed hp_capacity_w ({:.9} W)",
        preview.capacity_w,
        committed_hp_w
    );
}

/// Integrated fine-step (`dt = 30 s`, discrete FSM) delivery under Timed
/// defrost must converge to the coarse-step (`dt = 900 s`, continuous) model
/// rather than double-applying `time_fraction` for a -5.8% depression.
#[test]
fn timed_discrete_defrost_integrated_delivery_converges_to_continuous_model() {
    let make_cfg = |discrete: bool| {
        ideal_heater_config(|typed| {
            typed.common.heating_capacity_w = Some(10_000.0);
            typed.common.backup_capacity_w = Some(0.0);
            typed.common.fan_power_w = Some(0.0);
            typed.defrost.control = DefrostControl::Timed;
            typed.defrost.strategy = DefrostStrategy::Resistive;
            typed.defrost.defrost_time_fraction = 0.058;
            typed.defrost.resistive_defrost_capacity_w = 1_000.0;
            typed.defrost.resistive_defrost_zone_fraction = 0.0;
            typed.defrost.defrost_discrete_cycle = discrete;
        })
    };

    // Use dt = 30 s (divides default 210 s event duration evenly: 7 steps per event).
    let mut fine_env = env(18.0, -5.0, 0.002);
    fine_env.time_res = chrono::Duration::seconds(30);
    let mut coarse_env = env(18.0, -5.0, 0.002);
    coarse_env.time_res = chrono::Duration::seconds(900);

    let coarse_cfg = make_cfg(false);
    let mut coarse_eq = ASHPHeater::new(coarse_cfg.clone());
    coarse_eq.init(&coarse_cfg, &coarse_env).unwrap();
    coarse_eq
        .apply_control(&ControlSignal::IdealCapacity {
            capacity_w: 12_000.0,
            degraded: false,
        })
        .unwrap();
    coarse_eq.update_control(&coarse_env);
    let mut ports = thermal_ports();
    coarse_eq
        .step(&coarse_env, Duration::from_secs(900), &mut ports)
        .unwrap();
    let continuous_avg_w = coarse_eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
    assert!(continuous_avg_w > 0.0);

    let fine_cfg = make_cfg(true);
    let mut fine_eq = ASHPHeater::new(fine_cfg.clone());
    fine_eq.init(&fine_cfg, &fine_env).unwrap();
    // Seed EWMA at steady-state timed fraction so we measure steady periodic cycles
    // cleanly without startup ramp bias.
    fine_eq.core.defrost_cycle_tracker.ewma_time_fraction = 0.058;

    // Run 300 hours (36,000 steps of 30 s) at saturated load so integer-cycle
    // boundary truncation is tiny.
    const STEPS: usize = 3_600 * 10; // 300 h at 30 s = 36,000 steps
    let mut total_hp_w = 0.0;
    let mut defrost_steps = 0usize;
    for _ in 0..STEPS {
        fine_eq
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: 12_000.0,
                degraded: false,
            })
            .unwrap();
        fine_eq.update_control(&fine_env);
        let mut p = thermal_ports();
        fine_eq
            .step(&fine_env, Duration::from_secs(30), &mut p)
            .unwrap();
        let hp_w = fine_eq.telemetry().get(tk::HP_CAPACITY_W).unwrap_or(0.0);
        total_hp_w += hp_w;
        if fine_eq.telemetry().get(tk::DEFROST_CYCLE_STATE) == Some(1.0) {
            defrost_steps += 1;
        }
    }
    let discrete_avg_w = total_hp_w / (STEPS as f64);
    let realized_duty = defrost_steps as f64 / (STEPS as f64);
    assert!(
        (realized_duty - 0.058).abs() < 0.002,
        "discrete FSM duty ({realized_duty:.4}) must match configured 0.058"
    );
    let rel_diff = (discrete_avg_w - continuous_avg_w).abs() / continuous_avg_w;
    assert!(
        rel_diff < 0.005,
        "Timed discrete average delivery ({discrete_avg_w:.2} W) must converge to continuous \
         ({continuous_avg_w:.2} W), relative diff {:.2}% (double-applying time_fraction would \
         depress by ~5.8%)",
        rel_diff * 100.0
    );
}
