//! Unit tests for the PV part-load inverter, export cap, curtailment, and
//! Grid-code frequency-droop electrical pipeline.

use hares_types::{ControlSignal, telemetry_keys as tk};

use super::super::{
    DEFAULT_INVERTER_EFFICIENCY, Equipment, PvArraySpec, PvConfig, PvInverterModelConfig,
};
use super::as_nzs_settings;
use super::fixtures::{
    dim_front, front_surface_id, initialized_pv, initialized_pv_on_service, part_load_config,
    pvwatts_model, sandia_model, step_once, sunny_front, tabulated_model, very_sunny_front,
};
use super::{
    approx_eq, base_pv_typed_config, cat2_settings, en50549_1_settings, env_with_surfaces,
};
use crate::der1547_voltage::{VoltVarSettings, VoltWattSettings};

/// The `pv_watts` AC rating, part-load curve, apparent-power rating, and
/// grid-code active-power base all resolve to one value: the explicit
/// `inverter_capacity_w`, or the DC capacity divided by `dc_ac_ratio` when
/// omitted. A clipped sunny step and an over-frequency droop observe that
/// single rating end to end.
#[test]
fn pvwatts_rating_unifies_ac_curve_va_and_droop_base() {
    // Explicit capacity wins even when dc_ac_ratio would derive another
    // rating (5000 / 1.10 != 4000).
    for (inverter_capacity_w, dc_ac_ratio, expected_ac_w) in
        [(None, 1.10, 5000.0 / 1.10), (Some(4000.0), 1.10, 4000.0)]
    {
        let mut cfg = base_pv_typed_config();
        cfg.inverter_efficiency = None;
        cfg.inverter_capacity_w = inverter_capacity_w;
        cfg.system_losses_fraction = Some(0.0);
        cfg.inverter_model = Some(PvInverterModelConfig::PvWatts {
            nominal_efficiency: 0.96,
            dc_ac_ratio,
        });
        cfg.der_1547 = Some(cat2_settings());
        let sid = front_surface_id(&cfg);
        let sunny = very_sunny_front(sid);
        let (mut pv, nominal) = initialized_pv(cfg, vec![sunny.clone()]);

        step_once(&mut pv, &nominal);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), expected_ac_w);
        assert!(
            pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap() > 0.0,
            "the sunny fixture clips at the {expected_ac_w} W AC rating"
        );

        let mut high_frequency = nominal.clone();
        high_frequency.grid.frequency_hz = 60.536;
        step_once(&mut pv, &high_frequency);
        // Category II sheds 1/6 pu of the active-power rating at 60.536 Hz.
        approx_eq(
            pv.telemetry().get(tk::AC_POWER_KW).unwrap(),
            expected_ac_w * 5.0 / 6.0,
        );
    }
}

/// An omitted `inverter_capacity_va` follows the effective `pv_watts` rating:
/// the autonomous Volt-VAR request is 0.44 pu of it, whether the active-power
/// rating is derived or explicit.
#[test]
fn pvwatts_omitted_apparent_rating_follows_the_effective_active_rating() {
    for (inverter_capacity_w, expected_rating_w) in [(None, 5000.0 / 1.10), (Some(4000.0), 4000.0)]
    {
        let mut cfg = base_pv_typed_config();
        cfg.inverter_efficiency = None;
        cfg.inverter_capacity_w = inverter_capacity_w;
        cfg.inverter_model = Some(pvwatts_model());
        let mut der_1547 = cat2_settings();
        der_1547.volt_var = Some(VoltVarSettings {
            open_loop_response_time_s: Some(0.0),
            q_at_night: Some(true),
            ..Default::default()
        });
        cfg.der_1547 = Some(der_1547);
        let sid = front_surface_id(&cfg);
        let (mut pv, mut env) = initialized_pv(cfg, vec![dim_front(sid)]);
        env.grid.voltage_pu = 1.08;

        step_once(&mut pv, &env);

        approx_eq(
            pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap(),
            0.44 * expected_rating_w,
        );
    }
}

#[test]
fn pvwatts_checkpoint_restore_keeps_the_derived_rating() {
    let mut cfg = base_pv_typed_config();
    cfg.inverter_efficiency = None;
    cfg.inverter_capacity_w = None;
    cfg.inverter_model = Some(pvwatts_model());
    let sid = front_surface_id(&cfg);
    let sunny = very_sunny_front(sid);
    let (mut original, env) = initialized_pv(cfg.clone(), vec![sunny.clone()]);
    step_once(&mut original, &env);
    let state = original.save_state().expect("the PV state saves");

    let (mut restored, restored_env) = initialized_pv(cfg, vec![sunny]);
    restored.load_state(&state).expect("the PV state restores");

    step_once(&mut original, &env);
    step_once(&mut restored, &restored_env);
    for key in [tk::DC_POWER_KW, tk::AC_POWER_KW, tk::INVERTER_CLIPPING_KW] {
        assert_eq!(
            restored.telemetry().get(key).map(f64::to_bits),
            original.telemetry().get(key).map(f64::to_bits),
            "{key} must resume from the same derived inverter rating"
        );
    }
}

#[test]
fn a_part_load_inverter_is_dark_below_the_self_consumption_onset() {
    for model in [sandia_model(), tabulated_model()] {
        let cfg = part_load_config(model, None);
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![dim_front(sid)]);
        let ports = step_once(&mut pv, &env);
        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::INVERTER_EFFICIENCY), Some(0.0));
        assert_eq!(ports.electrical.generation_power_w, 0.0);
    }
}

#[test]
fn a_dark_part_load_inverter_suppresses_commanded_reactive_power() {
    for model in [sandia_model(), tabulated_model()] {
        let cfg = part_load_config(model, None);
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![dim_front(sid)]);
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
            .expect("the reactive command is accepted");

        let ports = step_once(&mut pv, &env);

        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
        assert_eq!(pv.core_output().flows.reactive_power_var, Some(0.0));
    }
}

fn part_load_volt_var_config(model: PvInverterModelConfig, q_at_night: bool) -> PvConfig {
    let mut cfg = part_load_config(model, None);
    let mut der_1547 = cat2_settings();
    der_1547.volt_var = Some(VoltVarSettings {
        open_loop_response_time_s: Some(0.0),
        q_at_night: Some(q_at_night),
        ..Default::default()
    });
    cfg.der_1547 = Some(der_1547);
    cfg
}

/// Installing a Volt-VAR curve does not bypass the part-load model's
/// night-tare clamp for an external reactive command.
#[test]
fn a_dark_part_load_inverter_suppresses_external_vars_with_a_curve_configured() {
    for model in [sandia_model(), tabulated_model()] {
        let cfg = part_load_volt_var_config(model, false);
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![dim_front(sid)]);
        pv.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
            .expect("the reactive command is accepted");

        let ports = step_once(&mut pv, &env);

        assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
        assert_eq!(pv.telemetry().get(tk::REACTIVE_POWER_KVAR), Some(0.0));
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
    }
}

/// The autonomous response alone may override that clamp, when its explicit
/// nighttime policy opts the inverter into STATCOM operation.
#[test]
fn a_dark_part_load_inverter_delivers_opted_in_autonomous_vars() {
    for model in [sandia_model(), tabulated_model()] {
        let cfg = part_load_volt_var_config(model, true);
        let sid = front_surface_id(&cfg);
        let (mut pv, mut env) = initialized_pv(cfg, vec![dim_front(sid)]);
        env.grid.voltage_pu = 1.08;

        let ports = step_once(&mut pv, &env);

        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 0.0);
        approx_eq(pv.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap(), 2200.0);
        approx_eq(ports.electrical.reactive_power_var, 2200.0);
    }
}

#[test]
fn part_load_inverters_convert_the_aggregate_dc_once() {
    for model in [sandia_model(), tabulated_model()] {
        let spec = PvArraySpec {
            capacity_w: 2000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            module_type: None,
            noct_c: None,
            array_type: None,
            sam_lut_path: None,
            attached_boundary_id: None,
            shading: None,
            iam: None,
            bifacial: None,
        };
        let mut cfg = part_load_config(model, None);
        cfg.capacity_w = 4000.0;
        cfg.arrays = Some(vec![spec.clone(), spec]);
        let sid = front_surface_id(&cfg);
        let mut front = dim_front(sid);
        front.direct_w_m2 = 40.0;
        let (mut pv, env) = initialized_pv(cfg, vec![front]);

        step_once(&mut pv, &env);

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        assert!(
            dc / 2.0 < 100.0 && dc > 100.0 && ac > 0.0,
            "each array is below the onset but their aggregate is online: dc={dc}, ac={ac}"
        );
        let expected = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc).0;
        approx_eq(ac, expected);
    }
}

#[test]
fn a_part_load_inverter_publishes_the_realised_efficiency_and_conserves_energy() {
    for model in [sandia_model(), tabulated_model()] {
        let cfg = part_load_config(model, None);
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
        step_once(&mut pv, &env);

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
        approx_eq(
            pv.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(),
            ac / dc,
        );
        assert_eq!(curt, 0.0);
        let (capped, hw_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
        approx_eq(capped + hw_clip, ac + clip + curt);
    }
}

#[test]
fn partial_bus_availability_scales_dc_extraction_and_books_unextracted_ac() {
    let cfg = part_load_config(sandia_model(), Some(1000.0));
    let sid = front_surface_id(&cfg);
    let sunny = very_sunny_front(sid);
    let (mut full_pv, full_env) = initialized_pv(cfg.clone(), vec![sunny.clone()]);
    step_once(&mut full_pv, &full_env);
    let full_ac = full_pv.telemetry().get(tk::AC_POWER_KW).unwrap();
    let full_dc = full_pv.telemetry().get(tk::DC_POWER_KW).unwrap();
    assert!(full_ac > 0.0 && full_dc > 0.0);

    let (mut partial_pv, mut transfer_env) = initialized_pv(cfg, vec![sunny]);
    transfer_env.grid.voltage_pu = 0.0;
    transfer_env.grid.island_bus_voltage_pu = Some(1.0);
    transfer_env.grid.main_energized_fraction = 0.5;
    step_once(&mut partial_pv, &transfer_env);
    let partial_ac = partial_pv.telemetry().get(tk::AC_POWER_KW).unwrap();
    let partial_dc = partial_pv.telemetry().get(tk::DC_POWER_KW).unwrap();
    approx_eq(partial_ac, full_ac * 0.5);
    approx_eq(partial_dc, full_dc * 0.5);
    let full_curtailment = full_pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
    let full_clipping = full_pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
    assert!(full_curtailment > 0.0 && full_clipping > 0.0);
    let full_potential = full_ac + full_curtailment + full_clipping;
    approx_eq(
        partial_pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(),
        full_curtailment * 0.5 + full_potential * 0.5,
    );
    approx_eq(
        partial_pv
            .telemetry()
            .get(tk::INVERTER_CLIPPING_KW)
            .unwrap(),
        full_clipping * 0.5,
    );
    let partial_curtailment = partial_pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
    let partial_clipping = partial_pv
        .telemetry()
        .get(tk::INVERTER_CLIPPING_KW)
        .unwrap();
    // Served, curtailed, and clipped potential account for the full-step resource.
    approx_eq(
        partial_ac + partial_curtailment + partial_clipping,
        full_potential,
    );
}

#[test]
fn an_export_cap_books_the_reduction_as_curtailment() {
    for model in [sandia_model(), tabulated_model()] {
        let cfg = part_load_config(model, Some(1000.0));
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
        step_once(&mut pv, &env);

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
        let (capped, hw_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
        let pre_clip = capped + hw_clip;
        assert!(pre_clip > 1000.0, "the cap binds: pre-clip {pre_clip}");
        approx_eq(ac, 1000.0);
        approx_eq(pre_clip, ac + clip + curt);
        approx_eq(curt, pre_clip - 1000.0);
    }
}

/// The coordinated site ceiling is ephemeral: after a curtailed prepared
/// step, the next prepare/step composes with the unchanged device export cap.
#[test]
fn prepared_site_budget_does_not_mutate_the_device_export_cap() {
    let cfg = part_load_config(sandia_model(), Some(1000.0));
    let sid = front_surface_id(&cfg);
    let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);

    pv.prepare_site_pv(&env, std::time::Duration::from_secs(900))
        .expect("prepare first step");
    approx_eq(pv.prepared_pv_availability_w().unwrap(), 1000.0);
    pv.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        max_ac_export_w: 400.0,
        ..Default::default()
    })
    .expect("site budget");
    step_once(&mut pv, &env);
    approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 400.0);
    let dc_w = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
    let (hardware_ac_w, _) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc_w);
    approx_eq(
        pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(),
        hardware_ac_w - 400.0,
    );

    pv.prepare_site_pv(&env, std::time::Duration::from_secs(900))
        .expect("prepare second step");
    approx_eq(pv.prepared_pv_availability_w().unwrap(), 1000.0);
    pv.set_site_export_allowances(crate::EquipmentSiteExportAllowances::default())
        .expect("uncapped site budget");
    step_once(&mut pv, &env);
    approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 1000.0);
}

/// The scalar path's prepared availability is post-hardware-cap, and a
/// tighter site budget leaves hardware clipping distinct from curtailment.
#[test]
fn prepared_scalar_pv_separates_hardware_clipping_from_site_curtailment() {
    let mut cfg = base_pv_typed_config();
    cfg.inverter_capacity_w = Some(3000.0);
    let sid = front_surface_id(&cfg);
    let (mut pv, env) = initialized_pv(cfg, vec![very_sunny_front(sid)]);

    pv.prepare_site_pv(&env, std::time::Duration::from_secs(900))
        .expect("prepare scalar PV");
    let raw_ac_w: f64 = pv
        .harvest
        .per_array_dc_w()
        .iter()
        .map(|dc| (dc * pv.inverter_efficiency).max(0.0))
        .sum();
    assert!(raw_ac_w > 3000.0, "the fixture must clip: {raw_ac_w} W");
    approx_eq(pv.prepared_pv_availability_w().unwrap(), 3000.0);

    pv.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        max_ac_export_w: 1000.0,
        ..Default::default()
    })
    .expect("site budget");
    step_once(&mut pv, &env);
    approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 1000.0);
    approx_eq(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(),
        raw_ac_w - 3000.0,
    );
    approx_eq(pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(), 2000.0);
}

#[test]
fn combined_operator_power_limit_and_export_cap_enforces_the_tighter_ceiling() {
    for (power_limit_w, export_limit_w, expected_ac_w) in
        [(1200.0, 2000.0, 1200.0), (2000.0, 1200.0, 1200.0)]
    {
        let cfg = part_load_config(sandia_model(), Some(export_limit_w));
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
        pv.apply_control(&ControlSignal::PowerLimit {
            max_power_w: power_limit_w,
            ramp_rate_w_per_s: None,
        })
        .expect("the power limit is accepted");
        step_once(&mut pv, &env);

        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
        let (hardware_ac, hardware_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
        assert!(hardware_ac > 2000.0, "both limits are below available AC");
        approx_eq(ac, expected_ac_w);
        approx_eq(clip, hardware_clip);
        approx_eq(curt, hardware_ac - expected_ac_w);
    }
}

#[test]
fn part_load_curtailment_fraction_precedes_the_export_cap() {
    let cfg = part_load_config(sandia_model(), Some(2000.0));
    let sid = front_surface_id(&cfg);
    let (mut pv, env) = initialized_pv(cfg, vec![very_sunny_front(sid)]);
    pv.apply_control(&ControlSignal::CurtailmentPercent { percent: 50.0 })
        .expect("the curtailment command is accepted");
    step_once(&mut pv, &env);

    let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
    let (hardware_ac, hardware_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
    let after_fraction = 0.5 * hardware_ac;
    assert!(hardware_clip > 0.0 && after_fraction > 2000.0);
    approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 2000.0);
    approx_eq(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(),
        hardware_clip,
    );
    approx_eq(
        pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(),
        after_fraction - 2000.0,
    );
}

#[test]
fn an_export_cap_without_a_part_load_model_preserves_scalar_hardware_clipping() {
    let mut baseline_cfg = base_pv_typed_config();
    baseline_cfg.inverter_capacity_w = Some(3000.0);
    let sid = front_surface_id(&baseline_cfg);
    let sunny = very_sunny_front(sid);
    let (mut baseline, env) = initialized_pv(baseline_cfg.clone(), vec![sunny.clone()]);
    step_once(&mut baseline, &env);
    let baseline_ac = baseline.telemetry().get(tk::AC_POWER_KW).unwrap();
    let baseline_clip = baseline.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
    let raw_ac = baseline_ac + baseline_clip;
    assert_eq!(baseline_ac, 3000.0);
    assert!(baseline_clip > 0.0);

    let mut capped_cfg = baseline_cfg;
    capped_cfg.export_limit_w = Some(1000.0);
    let (mut capped, env) = initialized_pv(capped_cfg, vec![sunny]);
    step_once(&mut capped, &env);
    let ac = capped.telemetry().get(tk::AC_POWER_KW).unwrap();
    let clip = capped.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
    let curt = capped.telemetry().get(tk::CURTAILMENT_KW).unwrap();

    approx_eq(ac, 1000.0);
    approx_eq(clip, baseline_clip);
    approx_eq(raw_ac, ac + clip + curt);
    approx_eq(
        capped.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(),
        DEFAULT_INVERTER_EFFICIENCY,
    );
}

#[test]
fn a_zero_export_cap_with_der1547_uses_the_hardware_rating() {
    let mut cfg = part_load_config(sandia_model(), Some(0.0));
    cfg.der_1547 = Some(cat2_settings());
    let sid = front_surface_id(&cfg);
    let (mut pv, env) = initialized_pv(cfg, vec![sunny_front(sid)]);
    // Initializing succeeds: the IEEE 1547 per-unit base is the hardware
    // inverter rating (5000 W), not the zero export cap.
    step_once(&mut pv, &env);
    let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
    let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
    let clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
    let curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();
    let (capped, hw_clip) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc);
    approx_eq(ac, 0.0);
    approx_eq(capped + hw_clip, ac + clip + curt);
    approx_eq(pv.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(), 0.0);
}

#[test]
fn a_part_load_inverter_reports_no_clipping_during_a_grid_outage() {
    let cfg = part_load_config(sandia_model(), None);
    let sid = front_surface_id(&cfg);
    let sunny = very_sunny_front(sid);
    let (mut pv, nominal) = initialized_pv(cfg, vec![sunny.clone()]);
    step_once(&mut pv, &nominal);
    assert!(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap() > 0.0,
        "the sunny nominal step clips at the AC rating"
    );

    let mut outage = env_with_surfaces(vec![sunny], 25.0);
    outage.grid.voltage_pu = 0.0;
    step_once(&mut pv, &outage);
    assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(0.0));
    assert_eq!(pv.telemetry().get(tk::DC_POWER_KW), Some(0.0));
    assert_eq!(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW),
        Some(0.0),
        "a dead bus books no hardware clipping"
    );
}

#[test]
fn an_export_cap_without_an_explicit_rating_uses_the_hardware_rating_for_der1547() {
    let mut cfg = base_pv_typed_config();
    cfg.export_limit_w = Some(4000.0);
    cfg.der_1547 = Some(cat2_settings());
    let sid = front_surface_id(&cfg);
    let sunny = very_sunny_front(sid);
    let (mut pv, nominal) = initialized_pv(cfg, vec![sunny.clone()]);
    step_once(&mut pv, &nominal);
    assert_eq!(pv.telemetry().get(tk::AC_POWER_KW), Some(4000.0));
    assert!(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap() > 0.0,
        "nominal irradiance clips at the 5000 W hardware rating before the export cap"
    );
    approx_eq(pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(), 1000.0);

    let mut high_frequency = env_with_surfaces(vec![sunny], 25.0);
    high_frequency.grid.frequency_hz = 60.536;
    step_once(&mut pv, &high_frequency);

    // The default hardware rating is the 5000 W DC nameplate, not the
    // legacy 4800 W nameplate-times-scalar-efficiency DER base. Category
    // II's 0.036 Hz deadband and 0.05 slope give a 1/6 pu reduction.
    let expected_ac = (0.8 - 1.0 / 6.0) * 5000.0;
    approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), expected_ac);
    approx_eq(
        pv.telemetry().get(tk::DC_POWER_KW).unwrap(),
        expected_ac / DEFAULT_INVERTER_EFFICIENCY,
    );
    assert_eq!(
        pv.telemetry().get(tk::INVERTER_CLIPPING_KW),
        Some(0.0),
        "droop back-calculates DC below the hardware rating, clearing pre-droop clipping"
    );
    // Export-cap curtailment remains distinct from hardware clipping.
    approx_eq(pv.telemetry().get(tk::CURTAILMENT_KW).unwrap(), 1000.0);
}

/// The 50 Hz grid-code interaction with the export cap and the part-load
/// inverter model: EN 50549-1's FrozenPower reference droops the
/// export-capped operating point (the pre-disturbance output, not the
/// hardware rating), and the DC follows through the model's exact inverse.
#[test]
fn en50549_1_pv_droop_composes_with_the_export_cap_and_the_part_load_inverse() {
    for inverter_model in [sandia_model(), tabulated_model()] {
        let mut cfg = part_load_config(inverter_model, Some(4000.0));
        cfg.der_1547 = Some(en50549_1_settings());
        let sid = front_surface_id(&cfg);
        let sunny = very_sunny_front(sid);
        let (mut pv, nominal) = initialized_pv_on_service(cfg, vec![sunny.clone()], 50.0);
        step_once(&mut pv, &nominal);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 4000.0);

        let mut high_frequency = nominal.clone();
        high_frequency.grid.frequency_hz = 50.70;
        step_once(&mut pv, &high_frequency);

        // The frozen pre-disturbance output is the export-capped 4000 W
        // (0.8 pu of the 5000 W hardware rating): at 0.5 Hz beyond the
        // 0.20 Hz deadband the frozen-power ramp sheds 0.2 x 0.8 pu.
        let expected_ac = (0.8 - 0.2 * 0.8) * 5000.0;
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), expected_ac);
        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let model = pv.inverter_model.as_ref().unwrap();
        let (curve_ac, curve_clip) = model.ac_from_dc(dc);
        approx_eq(curve_ac, expected_ac);
        assert_eq!(curve_clip, 0.0);
        assert_eq!(pv.telemetry().get(tk::INVERTER_CLIPPING_KW), Some(0.0));
    }
}

/// AS/NZS 4777.2's generation curve also composes with the export cap and
/// the part-load inverse: the over-frequency ramp scales the
/// export-capped operating point toward zero at f_Pmin.
#[test]
fn as_nzs_generation_droop_composes_with_the_export_cap_and_the_part_load_inverse() {
    for inverter_model in [sandia_model(), tabulated_model()] {
        let mut cfg = part_load_config(inverter_model, Some(4000.0));
        cfg.der_1547 = Some(as_nzs_settings());
        let sid = front_surface_id(&cfg);
        let sunny = very_sunny_front(sid);
        let (mut pv, nominal) = initialized_pv_on_service(cfg, vec![sunny.clone()], 50.0);
        step_once(&mut pv, &nominal);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 4000.0);

        let mut high_frequency = nominal.clone();
        high_frequency.grid.frequency_hz = 50.50;
        step_once(&mut pv, &high_frequency);

        // The export-capped 0.8 pu output at 50.50 Hz scales by
        // (f_Pmin - f)/(f_Pmin - f_ULCO) = (52.0 - 50.5)/(52.0 - 50.25).
        let expected_ac = 0.8 * ((52.0 - 50.5) / (52.0 - 50.25)) * 5000.0;
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), expected_ac);
        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let model = pv.inverter_model.as_ref().unwrap();
        let (curve_ac, curve_clip) = model.ac_from_dc(dc);
        approx_eq(curve_ac, expected_ac);
        assert_eq!(curve_clip, 0.0);
        assert_eq!(pv.telemetry().get(tk::INVERTER_CLIPPING_KW), Some(0.0));
    }
}

#[test]
fn a_part_load_inverter_back_calculates_dc_on_a_der1547_droop() {
    for inverter_model in [sandia_model(), tabulated_model()] {
        let mut cfg = part_load_config(inverter_model, None);
        cfg.der_1547 = Some(cat2_settings());
        let sid = front_surface_id(&cfg);
        let sunny = sunny_front(sid);
        let (mut pv, env_nominal) = initialized_pv(cfg, vec![sunny.clone()]);
        step_once(&mut pv, &env_nominal);
        let baseline_ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();

        let mut hi_f = env_with_surfaces(vec![sunny], 25.0);
        hi_f.grid.frequency_hz = 60.536;
        step_once(&mut pv, &hi_f);
        let ac = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let dc = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        assert!(
            ac < baseline_ac,
            "the droop sheds power: {ac} vs {baseline_ac}"
        );
        // The DC was recovered through the model's exact inverse, so
        // re-converting it returns the AC reference with zero clipping.
        let model = pv.inverter_model.as_ref().unwrap();
        let (curve_ac, curve_clip) = model.ac_from_dc(dc);
        approx_eq(curve_ac, ac);
        assert_eq!(curve_clip, 0.0);
        assert_eq!(pv.telemetry().get(tk::INVERTER_CLIPPING_KW), Some(0.0));
        approx_eq(
            pv.telemetry().get(tk::INVERTER_EFFICIENCY).unwrap(),
            ac / dc,
        );
    }
}

/// At the Volt-Watt plateau the active-power ceiling is the hardware
/// rating, so the model's hardware clip remains visible. A deeper ceiling
/// backs the DC operating point below the clipping onset and clears it.
#[test]
fn a_clipping_part_load_inverter_keeps_hardware_clipping_at_the_volt_watt_plateau() {
    for inverter_model in [sandia_model(), tabulated_model()] {
        let mut baseline_cfg = part_load_config(inverter_model.clone(), None);
        baseline_cfg.system_losses_fraction = Some(0.0);
        let sid = front_surface_id(&baseline_cfg);
        let sunny = very_sunny_front(sid);
        let (mut baseline, baseline_env) = initialized_pv(baseline_cfg, vec![sunny.clone()]);
        step_once(&mut baseline, &baseline_env);
        let baseline_ac_w = baseline.telemetry().get(tk::AC_POWER_KW).unwrap();
        let baseline_clip_w = baseline.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        assert!(baseline_clip_w > 0.0, "the fixture clips at nominal");

        let mut cfg = part_load_config(inverter_model, None);
        cfg.system_losses_fraction = Some(0.0);
        let mut der_1547 = cat2_settings();
        der_1547.volt_watt = Some(VoltWattSettings {
            open_loop_response_time_s: Some(0.0),
            ..Default::default()
        });
        cfg.der_1547 = Some(der_1547);
        let sid = front_surface_id(&cfg);
        let (mut pv, env) = initialized_pv(cfg, vec![very_sunny_front(sid)]);
        step_once(&mut pv, &env);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), baseline_ac_w);
        approx_eq(
            pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(),
            baseline_clip_w,
        );

        let mut high_voltage = env.clone();
        high_voltage.grid.voltage_pu = 1.10;
        step_once(&mut pv, &high_voltage);
        approx_eq(pv.telemetry().get(tk::AC_POWER_KW).unwrap(), 0.0);
        approx_eq(pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap(), 0.0);
    }
}

#[test]
fn a_clipping_part_load_inverter_clears_pre_droop_clipping_on_der1547_droop() {
    for inverter_model in [sandia_model(), tabulated_model()] {
        let mut cfg = part_load_config(inverter_model, None);
        cfg.system_losses_fraction = Some(0.0);
        cfg.der_1547 = Some(cat2_settings());
        let sid = front_surface_id(&cfg);
        let sunny = very_sunny_front(sid);
        let (mut pv, nominal) = initialized_pv(cfg, vec![sunny.clone()]);

        // Nominal: the inverter clips at its 5000 W AC rating.
        step_once(&mut pv, &nominal);
        let nominal_clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        assert!(
            nominal_clip > 0.0,
            "the sunny nominal step must clip at the AC rating, got {nominal_clip}"
        );
        assert_eq!(pv.telemetry().get(tk::CURTAILMENT_KW), Some(0.0));

        // Over-frequency excursion: droop sheds active power and back-calculates
        // DC to the unclipped curve operating point.
        let mut hi_f = env_with_surfaces(vec![sunny], 25.0);
        hi_f.grid.frequency_hz = 60.536;
        step_once(&mut pv, &hi_f);

        let dc_w = pv.telemetry().get(tk::DC_POWER_KW).unwrap();
        let ac_w = pv.telemetry().get(tk::AC_POWER_KW).unwrap();
        let reported_clip = pv.telemetry().get(tk::INVERTER_CLIPPING_KW).unwrap();
        let reported_curt = pv.telemetry().get(tk::CURTAILMENT_KW).unwrap();

        let (curve_ac_w, curve_clip_w) = pv.inverter_model.as_ref().unwrap().ac_from_dc(dc_w);
        approx_eq(curve_ac_w, ac_w);
        assert_eq!(
            curve_clip_w, 0.0,
            "the reported DC is below the clipping onset"
        );
        assert_eq!(
            reported_clip, 0.0,
            "the reported DC/AC pair is unclipped, so inverter_clipping_kw must be zero"
        );
        assert_eq!(
            reported_curt, 0.0,
            "without an operator or export limit, curtailment_kw remains zero"
        );
    }
}
