//! Hot-loop telemetry slot-cache, observe clamp diagnostic, and wet-bulb
//! reuse characterization tests for [`AirConditioner`].

use std::collections::BTreeMap;
use std::time::Duration;

use hares_types::{
    ControlSignal, EnvironmentState, HumidityAccumulator, OperatingMode, PortSlots,
    ThermalAccumulator, ZoneId, telemetry_keys as tk,
};

use super::{
    AirConditioner, CoolingCore, Equipment, EquipmentConfig, SpeedControlMode, ac_config,
    ac_config_with, env, env_at_second, step_idle_windows,
};

fn telemetry_bits(telemetry: &hares_types::Telemetry) -> BTreeMap<&str, u64> {
    telemetry
        .iter()
        .map(|(key, value)| (key, value.to_bits()))
        .collect()
}

/// A checkpoint restore that changes the telemetry schema (a never-cooled
/// blob drops the `shr` key, bumping the generation) must leave the
/// target's warm slot caches addressing the right channels on the next
/// step: the post-restore step must publish exactly the values of a
/// reference restored from the same blob with never-warmed caches.
#[test]
fn restore_then_step_refreshes_stale_slot_caches() {
    let mut cfg = ac_config();
    cfg.zone_capacitance_j_per_k = 7_200_000.0;
    let cool_env = env_at_second(28.0, 35.0, 0);

    // The blob: a never-cooled unit, its map without the shr key.
    let mut source = AirConditioner::new(cfg.clone());
    let mut source_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    source.init(&cfg, &env_at_second(20.0, 20.0, 0)).unwrap();
    step_idle_windows(&mut source, &mut source_ports);
    let state = source.save_state().unwrap();

    // The target cooled before the restore, so its caches were resolved
    // against a schema that carried shr; the restore drops shr.
    let mut target = AirConditioner::new(cfg.clone());
    let mut target_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    target.init(&cfg, &cool_env).unwrap();
    target.update_control(&cool_env);
    target
        .step(&cool_env, Duration::from_secs(60), &mut target_ports)
        .unwrap();
    target_ports.zero();
    target.load_state(&state).unwrap();

    // The reference: restored from the same blob, caches never warmed
    // against the pre-restore schema.
    let mut reference = AirConditioner::new(cfg.clone());
    let mut reference_ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    reference.init(&cfg, &cool_env).unwrap();
    reference.load_state(&state).unwrap();

    target.update_control(&cool_env);
    target
        .step(&cool_env, Duration::from_secs(60), &mut target_ports)
        .unwrap();
    reference.update_control(&cool_env);
    reference
        .step(&cool_env, Duration::from_secs(60), &mut reference_ports)
        .unwrap();

    let target_map = telemetry_bits(target.telemetry());
    let reference_map = telemetry_bits(reference.telemetry());
    assert!(
        reference
            .telemetry()
            .get(tk::ELECTRIC_KW)
            .is_some_and(|w| w > 0.0),
        "fixture: the restored step must publish a positive electric draw so the \
         parity comparison is not vacuous"
    );
    assert!(
        reference_map.contains_key(tk::SHR),
        "fixture: the restored cooling step must register the shr channel"
    );
    assert!(
        reference
            .telemetry()
            .get(tk::EBM_BASELINE_POWER_KW)
            .is_some_and(|w| w > 0.0),
        "fixture: the restored cooling step must publish nonzero EBM telemetry"
    );
    assert_eq!(
        target_map, reference_map,
        "a restored unit's step must publish exactly a reference restored \
         from the same blob; a stale slot cache would write the wrong channel"
    );
}

/// Re-initializing a used unit replaces its telemetry schema. The next
/// step must refresh every warm cache, including the shared EBM writer,
/// and agree with a newly constructed unit bit for bit.
#[test]
fn reinitialization_then_step_matches_a_new_instance() {
    let mut cfg = ac_config();
    cfg.zone_capacitance_j_per_k = 7_200_000.0;
    let environment = env_at_second(28.0, 35.0, 0);

    let idle_environment = env_at_second(20.0, 20.0, 0);
    let mut reused = AirConditioner::new(cfg.clone());
    reused.init(&cfg, &idle_environment).unwrap();
    reused.update_control(&idle_environment);
    let mut reused_ports = PortSlots::from_declarations(reused.ports());
    reused
        .step(
            &idle_environment,
            Duration::from_secs(60),
            &mut reused_ports,
        )
        .unwrap();

    reused.init(&cfg, &environment).unwrap();
    assert!(
        !reused.telemetry().contains_key(tk::SHR),
        "re-init must restore the never-cooled telemetry timeline"
    );
    let mut fresh = AirConditioner::new(cfg.clone());
    fresh.init(&cfg, &environment).unwrap();

    reused.update_control(&environment);
    fresh.update_control(&environment);
    reused_ports.zero();
    let mut fresh_ports = PortSlots::from_declarations(fresh.ports());
    reused
        .step(&environment, Duration::from_secs(60), &mut reused_ports)
        .unwrap();
    fresh
        .step(&environment, Duration::from_secs(60), &mut fresh_ports)
        .unwrap();

    assert!(
        fresh
            .telemetry()
            .get(tk::EBM_BASELINE_POWER_KW)
            .is_some_and(|w| w > 0.0),
        "fixture: the comparison must include nonzero EBM telemetry"
    );
    assert_eq!(
        telemetry_bits(reused.telemetry()),
        telemetry_bits(fresh.telemetry())
    );
    assert_eq!(reused.core_output(), fresh.core_output());
    assert_eq!(reused_ports, fresh_ports);
}

/// The observe feature's high-side curve-index clamp diagnostic must
/// publish through the shared helper slot cache: the marker telemetry
/// carries the blend speed fraction the warning names.
#[cfg(feature = "observe")]
#[test]
fn high_side_curve_clamp_telemetry_is_published() {
    let cfg = ac_config_with(|typed| {
        typed.number_of_speeds = 2;
        typed.stage_capacities_w = Some(vec![4_000.0, 4_000.0]);
        typed.stage_eirs = Some(vec![0.33, 0.33]);
        typed.fan_power_w = Some(0.0);
        typed.startup_cd = Some(0.0);
        typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
    });
    let environment = env(26.0, 0.010, 19.0, 35.0);

    let mut core = CoolingCore::new(cfg.clone(), false);
    core.init(&cfg, &environment).unwrap();
    core.hvac.config.biquadratic_coeffs = vec![
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        [0.5, 0.0, 0.0, 0.0, 0.0, 0.0],
        [2.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ];
    core.operating_mode = OperatingMode::Cooling;
    core.hvac.runtime.duty_cycle = 1.0;
    core.hvac.config.speed_control_mode = SpeedControlMode::MultiSpeedInterpolated;
    core.hvac.runtime.last_speed_index = 1;
    core.hvac.runtime.last_speed_frac = 0.5;

    core.calculate_performance(&environment, 15.0).unwrap();

    assert_eq!(
        core.telemetry.get(tk::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC),
        Some(0.5),
        "the observe clamp marker must carry the clamped blend speed fraction"
    );
}

// -----------------------------------------------------------------
// Wet-bulb reuse characterization.
//
// The bit-guarded wet-bulb reuse below `calculate_performance` claims
// zero-ULP parity with always running the iterative psychrometric
// solve. These digests record the wet-bulb-sensitive output of one
// cooling step under that always-solve baseline, across fan-heat, humidity,
// and speed-mode matrix. A digest change is a physics change: it needs
// deliberate re-baselining, never a quiet test update.

/// The observable output of one cooling step, in a fixed order: the
/// wet-bulb-sensitive telemetry channels, the core flows, and the
/// step's port contributions.
const STEP_SNAPSHOT_LEN: usize = 23;

/// One name per snapshot slot: the telemetry channels' own keys, then
/// the core-flow and port contributions.
const STEP_SNAPSHOT_TELEMETRY_KEYS: [&str; 15] = [
    tk::HIGH_SIDE_CURVE_CLAMPED_SPEED_FRAC,
    tk::COOLING_OAT_LOCKOUT,
    tk::COP,
    tk::RUNTIME_FRACTION,
    tk::COMPRESSOR_KW,
    tk::FAN_KW,
    tk::SUPPLY_TEMP_C,
    tk::APPARATUS_DEW_POINT_C,
    tk::BYPASS_FACTOR,
    tk::SPEED_INDEX,
    tk::SPEED_FRAC,
    tk::PART_LOAD_RATIO,
    tk::PART_LOAD_FACTOR,
    tk::STARTUP_MULTIPLIER,
    tk::DUTY_CYCLE,
];

const STEP_SNAPSHOT_NAMES: [&str; STEP_SNAPSHOT_LEN - STEP_SNAPSHOT_TELEMETRY_KEYS.len()] = [
    "flows_thermal_output_w",
    "flows_sensible_cooling_w",
    "flows_latent_cooling_w",
    "port_load_power_w",
    "port_reactive_power_var",
    "port_sensible_gain_w",
    "port_latent_gain_w",
    "port_moisture_mass_flow_kg_s",
];

fn step_snapshot(eq: &AirConditioner, ports: &PortSlots) -> [f64; STEP_SNAPSHOT_LEN] {
    let mut out = [0.0_f64; STEP_SNAPSHOT_LEN];
    let mut i = 0;
    for key in STEP_SNAPSHOT_TELEMETRY_KEYS {
        out[i] = eq.telemetry().get(key).unwrap_or(f64::NAN);
        i += 1;
    }
    let flows = &eq.core_output().flows;
    out[i] = flows.thermal_output_w.unwrap_or(f64::NAN);
    i += 1;
    out[i] = flows.sensible_cooling_w.unwrap_or(f64::NAN);
    i += 1;
    out[i] = flows.latent_cooling_w.unwrap_or(f64::NAN);
    i += 1;
    out[i] = ports.electrical.load_power_w;
    i += 1;
    out[i] = ports.electrical.reactive_power_var;
    i += 1;
    out[i] = ports.thermal[0].sensible_gain_w;
    i += 1;
    out[i] = ports.thermal[0].latent_gain_w;
    i += 1;
    out[i] = ports.humidity[0].moisture_mass_flow_kg_s;
    out
}

fn run_cooling_step(
    cfg: &EquipmentConfig,
    env: &EnvironmentState,
    mode: SpeedControlMode,
    identity_curves: bool,
    expected_initial_selection: Option<(usize, f64)>,
    ideal_capacity_w: Option<f64>,
) -> crate::Result<[f64; STEP_SNAPSHOT_LEN]> {
    let mut eq = AirConditioner::new(cfg.clone());
    eq.init(cfg, env).unwrap();
    eq.core.hvac.config.speed_control_mode = mode;
    if identity_curves {
        eq.core.hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 8];
    }
    eq.core.hvac.runtime.duty_cycle = 1.0;
    if let Some((speed_index, speed_frac)) = expected_initial_selection {
        // Seed the previous selection for modes whose minimum-time guard
        // reads it, then let normal control make this step's selection.
        eq.core.hvac.runtime.last_speed_index = speed_index;
        eq.core.hvac.runtime.last_speed_frac = speed_frac;
    }
    eq.update_control(env);
    if let Some((speed_index, speed_frac)) = expected_initial_selection {
        assert_eq!(eq.core.hvac.runtime.last_speed_index, speed_index);
        assert_eq!(
            eq.core.hvac.runtime.last_speed_frac.to_bits(),
            speed_frac.to_bits(),
            "normal control must select the scenario's initial bracket"
        );
    }
    if let Some(capacity_w) = ideal_capacity_w {
        eq.apply_control(&ControlSignal::IdealCapacity {
            capacity_w,
            degraded: false,
        })
        .unwrap();
    }
    let mut ports = PortSlots {
        thermal: vec![ThermalAccumulator::new(ZoneId(1))],
        humidity: vec![HumidityAccumulator::new(ZoneId(1))],
        ..PortSlots::default()
    };
    eq.step(env, Duration::from_secs(60), &mut ports)?;
    Ok(step_snapshot(&eq, &ports))
}

fn assert_step_matches_golden(
    actual: &[f64; STEP_SNAPSHOT_LEN],
    golden: &[u64; STEP_SNAPSHOT_LEN],
    label: &str,
) {
    for (i, (a, e)) in actual.iter().zip(golden).enumerate() {
        let name = if i < STEP_SNAPSHOT_TELEMETRY_KEYS.len() {
            STEP_SNAPSHOT_TELEMETRY_KEYS[i]
        } else {
            STEP_SNAPSHOT_NAMES[i - STEP_SNAPSHOT_TELEMETRY_KEYS.len()]
        };
        assert_eq!(
            a.to_bits(),
            *e,
            "{label}: step output '{name}' deviated bitwise from the always-solve baseline"
        );
    }
}

const DUCTED_FIXED_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400743331e1d484a,
    0x3ff0000000000000,
    0x40a4d31265ea597c,
    0x4074c1d78bfe7498,
    0x402c2227eea91749,
    0x4028260ae213df02,
    0x3fc17b7ed28ed3d1,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bcfac35ec842b2,
    0xc0b90701e66e4e6b,
    0xc094ff7bc4676e40,
    0x40a76b4d576a280f,
    0x408e2d54927cf89b,
    0xc0b7bae46dae6722,
    0xc094ff7bc4676e40,
    0xbf419b7ab7e6f32b,
];

const DUCTLESS_FIXED_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400724c20863a90f,
    0x3ff0000000000000,
    0x40a4d135a8f65a27,
    0x0000000000000000,
    0x402b962d5000b4c2,
    0x4027b47d95164b72,
    0x3fc18f3683e991b9,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0be1c904f3331d4,
    0xc0b84d99bd027267,
    0xc0973bda48c2fdb4,
    0x40a4d135a8f65a27,
    0x40884969451f6931,
    0xc0b84d99bd027267,
    0xc0973bda48c2fdb4,
    0xbf437b6cec5546c2,
];

const DUCTED_NEGATIVE_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4020000000000000,
    0x3ff0000000000000,
    0x3f7e1c94cff50f26,
    0x4074c1d78bfe7498,
    0x403aa6cc3abefee2,
    0x403aa6cc3abefee2,
    0x3ff0000000000000,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0d56e456e9cd2fc,
    0xc0d5c14cccccccce,
    0x8000000000000000,
    0x4074c1f5a893448d,
    0x4067870dff050f6d,
    0xc0d56e456e9cd2fc,
    0x0000000000000000,
    0x0000000000000000,
];

const DUCTLESS_NEGATIVE_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4020000000000000,
    0x3ff0000000000000,
    0x3f7e1c94cff50f26,
    0x0000000000000000,
    0x403a000000000000,
    0x403a000000000000,
    0x3ff0000000000000,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0d5c14cccccccce,
    0xc0d5c14cccccccce,
    0x8000000000000000,
    0x3f7e1c94cff50f26,
    0x3f6190ac23f99e2e,
    0xc0d5c14cccccccce,
    0x0000000000000000,
    0x0000000000000000,
];

const DUCTED_SIGNED_ZERO_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4020000000000000,
    0x3ff0000000000000,
    0x3f7e1c94cff50f26,
    0x4074c1d78bfe7498,
    0x403aa6cc3abefee2,
    0x403aa6cc3abefee2,
    0x3ff0000000000000,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0d56e456e9cd2fc,
    0xc0d5c14cccccccce,
    0x8000000000000000,
    0x4074c1f5a893448d,
    0x4067870dff050f6d,
    0xc0d56e456e9cd2fc,
    0x0000000000000000,
    0x0000000000000000,
];

const DUCTLESS_SIGNED_ZERO_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4020000000000000,
    0x3ff0000000000000,
    0x3f7e1c94cff50f26,
    0x0000000000000000,
    0x403a000000000000,
    0x403a000000000000,
    0x3ff0000000000000,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0d5c14cccccccce,
    0xc0d5c14cccccccce,
    0x8000000000000000,
    0x3f7e1c94cff50f26,
    0x3f6190ac23f99e2e,
    0xc0d5c14cccccccce,
    0x0000000000000000,
    0x0000000000000000,
];

/// Ductless units (zero fan shaft heat) take the zone wet-bulb reuse on
/// every selection; ducted units re-solve at the fan-heated dry-bulb.
/// Negative and signed-zero humidity ratios clamp identically in both
/// paths, so every scenario's full step output must stay bit-for-bit on
/// the always-solve baseline.
#[test]
fn cooling_step_golden_parity_across_fan_heat_and_humidity_edges() {
    let ducted = ac_config();
    let ductless = ac_config_with(|typed| {
        typed.fan_power_w = Some(0.0);
    });
    for &(label, cfg, humidity_ratio, golden) in &[
        ("ducted_fixed", &ducted, 0.010, &DUCTED_FIXED_GOLDEN),
        ("ductless_fixed", &ductless, 0.010, &DUCTLESS_FIXED_GOLDEN),
        (
            "ducted_negative_humidity",
            &ducted,
            -0.005,
            &DUCTED_NEGATIVE_HUMIDITY_GOLDEN,
        ),
        (
            "ductless_negative_humidity",
            &ductless,
            -0.005,
            &DUCTLESS_NEGATIVE_HUMIDITY_GOLDEN,
        ),
        (
            "ducted_signed_zero_humidity",
            &ducted,
            -0.0,
            &DUCTED_SIGNED_ZERO_HUMIDITY_GOLDEN,
        ),
        (
            "ductless_signed_zero_humidity",
            &ductless,
            -0.0,
            &DUCTLESS_SIGNED_ZERO_HUMIDITY_GOLDEN,
        ),
    ] {
        let snapshot = run_cooling_step(
            cfg,
            &env(26.0, humidity_ratio, 19.0, 35.0),
            SpeedControlMode::SingleSpeed,
            false,
            None,
            None,
        )
        .expect("cooling step must succeed");
        assert_step_matches_golden(&snapshot, golden, label);
    }
}

const SINGLE_SPEED_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400743331e1d484a,
    0x3ff0000000000000,
    0x4094d31265ea597c,
    0x4064c1d78bfe7498,
    0x402c2227eea91749,
    0x4028260ae213df02,
    0x3fc17b7ed28ed3d1,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0acfac35ec842b2,
    0xc0a90701e66e4e6b,
    0xc084ff7bc4676e40,
    0x40976b4d576a280f,
    0x407e2d54927cf89b,
    0xc0a7bae46dae6722,
    0xc084ff7bc4676e40,
    0xbf319b7ab7e6f32b,
];

const TWO_SPEED_SETPOINT_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400743331e1d484a,
    0x3ff0000000000000,
    0x40a4d31265ea597c,
    0x4074c1d78bfe7498,
    0x402c2227eea91749,
    0x4028260ae213df02,
    0x3fc17b7ed28ed3d1,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bcfac35ec842b2,
    0xc0b90701e66e4e6b,
    0xc094ff7bc4676e40,
    0x40a76b4d576a280f,
    0x408e2d54927cf89b,
    0xc0b7bae46dae6722,
    0xc094ff7bc4676e40,
    0xbf419b7ab7e6f32b,
];

const TWO_SPEED_TIME_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400743331e1d484a,
    0x3ff0000000000000,
    0x4094d31265ea597c,
    0x4064c1d78bfe7498,
    0x402c2227eea91749,
    0x4028260ae213df02,
    0x3fc17b7ed28ed3d1,
    0x0000000000000000,
    0x3fe70a3d70a3d70a,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0acfac35ec842b2,
    0xc0a90701e66e4e6b,
    0xc084ff7bc4676e40,
    0x40976b4d576a280f,
    0x407e2d54927cf89b,
    0xc0a7bae46dae6722,
    0xc084ff7bc4676e40,
    0xbf319b7ab7e6f32b,
];

const TWO_SPEED_ALTERNATING_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400743331e1d484a,
    0x3ff0000000000000,
    0x40a4d31265ea597c,
    0x4074c1d78bfe7498,
    0x402c2227eea91749,
    0x4028260ae213df02,
    0x3fc17b7ed28ed3d1,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bcfac35ec842b2,
    0xc0b90701e66e4e6b,
    0xc094ff7bc4676e40,
    0x40a76b4d576a280f,
    0x408e2d54927cf89b,
    0xc0b7bae46dae6722,
    0xc094ff7bc4676e40,
    0xbf419b7ab7e6f32b,
];

const MULTI_SPEED_INTERPOLATED_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4006fb79ef88d5e3,
    0x3ff0000000000000,
    0x409f34d6dfb25df9,
    0x406f22c351fdaee4,
    0x402ac671a56959d4,
    0x40270b54cbad2288,
    0x3fc1ac2854d8812b,
    0x0000000000000000,
    0x3fe0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0b5707afe09e60d,
    0xc0b170b30dfc5f7a,
    0xc093e3782a75d028,
    0x40a18c97a4f909eb,
    0x40869d77572e0da4,
    0xc0b0779cf36c7203,
    0xc093e3782a75d028,
    0xbf40ad538c71818d,
];

const VARIABLE_IDEAL_RESELECT_MOVES_CAPACITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400eb4dd13455f6d,
    0x3ff0000000000000,
    0x40945a9f99bac52e,
    0x406ac7cb18bbc0b9,
    0x402c2227eea91748,
    0x4028260ae213df02,
    0x3fc17b7ed28ed3d0,
    0x3ff0000000000000,
    0x3fe2923fe6bdd7cc,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0b2b1c1a73a21fa,
    0xc0b02515b45a256c,
    0xc08b17525d2ed4a0,
    0x4097b398fcd23d45,
    0x407f55bd3f6b7df5,
    0xc0ae9daeb7288ecc,
    0xc08b17525d2ed4a0,
    0xbf36b771801b36fe,
];

/// Every discrete speed-control mode must stay bit-for-bit on the
/// always-solve baseline.
#[test]
fn cooling_step_golden_parity_across_speed_control_modes() {
    let two_stage = ac_config_with(|typed| {
        typed.number_of_speeds = 2;
        typed.stage_capacities_w = Some(vec![4_000.0, 8_000.0]);
        typed.stage_eirs = Some(vec![0.33, 0.33]);
        typed.stage_shrs = Some(vec![0.75, 0.75]);
        typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
    });
    for &(label, mode, golden) in &[
        (
            "single_speed",
            SpeedControlMode::SingleSpeed,
            &SINGLE_SPEED_GOLDEN,
        ),
        (
            "two_speed_setpoint",
            SpeedControlMode::TwoSpeedSetpoint,
            &TWO_SPEED_SETPOINT_GOLDEN,
        ),
        (
            "two_speed_time",
            SpeedControlMode::TwoSpeedTime,
            &TWO_SPEED_TIME_GOLDEN,
        ),
        (
            "two_speed_alternating",
            SpeedControlMode::TwoSpeedAlternating,
            &TWO_SPEED_ALTERNATING_GOLDEN,
        ),
        (
            "multi_speed_interpolated",
            SpeedControlMode::MultiSpeedInterpolated,
            &MULTI_SPEED_INTERPOLATED_GOLDEN,
        ),
    ] {
        let expected_initial_selection = match mode {
            SpeedControlMode::SingleSpeed => Some((0, 1.0)),
            // A fresh `TwoSpeedTime` cycle has no previous zone temperature,
            // so the wrong-way check starts it at low speed.
            SpeedControlMode::TwoSpeedTime => Some((0, 0.72)),
            SpeedControlMode::TwoSpeedSetpoint | SpeedControlMode::TwoSpeedAlternating => {
                Some((1, 1.0))
            }
            SpeedControlMode::MultiSpeedInterpolated => Some((0, 0.5)),
            SpeedControlMode::VariableSpeedIdeal => None,
        };
        // At 24.375 C the interpolated unit's normal control selection
        // is 75% of the two-stage ladder: stage 0 at fraction 0.5.
        let zone_temp_c = if label == "multi_speed_interpolated" {
            24.375
        } else {
            26.0
        };
        let snapshot = run_cooling_step(
            &two_stage,
            &env(zone_temp_c, 0.010, 19.0, 35.0),
            mode,
            false,
            expected_initial_selection,
            None,
        )
        .expect("cooling step must succeed");
        assert_step_matches_golden(&snapshot, golden, label);
    }
}

const VARIABLE_IDEAL_RESELECT_PRESERVES_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4010000000000000,
    0x3ff0000000000000,
    0x408f400000000000,
    0x4064c1d78bfe7498,
    0x402a1037dd159bcd,
    0x402642bec19858da,
    0x3fc1b0867c3f6068,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0adf3e2874018b6,
    0xc0a7ad1bc5ed9df4,
    0xc08e4b90e8498830,
    0x4092383af17fce93,
    0x40781c69c640e58a,
    0xc0a660fe4d2db6aa,
    0xc08e4b90e8498830,
    0xbf39673d31c82534,
];

const VARIABLE_IDEAL_RESELECT_MOVES_DB_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400eeaaff9464986,
    0x3ff0000000000000,
    0x4080fb288e88d962,
    0x40693815bf45f193,
    0x402ccfbb37926966,
    0x4028b2607da08b86,
    0x3fc162cefde7b729,
    0x0000000000000000,
    0x3fb375a9f3f73140,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc09da8fd481741ce,
    0xc09beaa9abfd8b19,
    0xc07395595009d39c,
    0x4087492dfe5a55c7,
    0x40710d4225e130ed,
    0xc098c3a6f414cce7,
    0xc07395595009d39c,
    0xbf206bd2009ec152,
];

/// The ideal variable-speed path reselects its bracket from the solver's
/// capacity request, so every reselection outcome must stay bit-for-bit
/// on the always-solve baseline. The fan's shaft-heat delta-K is
/// airflow-independent up to floating-point rounding (fan power and mass
/// flow both scale with the stage's airflow), so a reselected stage
/// usually keeps the entering dry-bulb bit for bit and reuses the first
/// selection's wet-bulb: both the mid-ladder 5 kW request and the exact
/// half-ladder 4 kW request do. The 750 W fan case pins a request whose
/// reselected airflow rounds the delta-K one ULP away, moving the
/// entering dry-bulb and taking the wet-bulb re-solve. A fan-heat math
/// change can land that request back on the preserving branch, so
/// re-pick a moving request when re-baselining it.
#[test]
fn variable_speed_ideal_reselection_golden_parity() {
    let variable_cfg = |fan_power_w: Option<f64>| {
        ac_config_with(|typed| {
            typed.number_of_speeds = 4;
            typed.stage_capacities_w = Some(vec![2_000.0, 4_000.0, 6_000.0, 8_000.0]);
            typed.stage_eirs = Some(vec![0.25; 4]);
            typed.stage_shrs = Some(vec![0.75; 4]);
            typed.fan_power_w = fan_power_w;
            typed.startup_cd = Some(0.0);
            typed.hysteresis_c = Some(hares_types::MIN_THERMOSTAT_BAND_C);
        })
    };
    let variable = variable_cfg(None);
    let variable_high_fan = variable_cfg(Some(750.0));
    // The exact half-ladder boundary: normal control selects stage 0 at
    // fraction 1.0, and the 4 kW request reselects that same point.
    let preserve_zone_c = 24.0 - hares_types::MIN_THERMOSTAT_BAND_C * 0.2 + 0.25;
    let reselects = &[
        (
            "variable_ideal_reselect_moves_capacity",
            &variable,
            false,
            26.0,
            None,
            Some(-5_000.0),
            &VARIABLE_IDEAL_RESELECT_MOVES_CAPACITY_GOLDEN,
        ),
        (
            "variable_ideal_reselect_preserves",
            &variable,
            true,
            preserve_zone_c,
            Some((0, 1.0)),
            Some(-4_000.0),
            &VARIABLE_IDEAL_RESELECT_PRESERVES_GOLDEN,
        ),
        (
            "variable_ideal_reselect_moves_dry_bulb",
            &variable_high_fan,
            false,
            26.0,
            None,
            Some(-2_100.0),
            &VARIABLE_IDEAL_RESELECT_MOVES_DB_GOLDEN,
        ),
    ];
    for &(
        label,
        cfg,
        identity_curves,
        zone_temp_c,
        expected_initial_selection,
        ideal_capacity_w,
        golden,
    ) in reselects
    {
        let snapshot = run_cooling_step(
            cfg,
            &env(zone_temp_c, 0.010, 19.0, 35.0),
            SpeedControlMode::VariableSpeedIdeal,
            identity_curves,
            expected_initial_selection,
            ideal_capacity_w,
        )
        .expect("cooling step must succeed");
        assert_step_matches_golden(&snapshot, golden, label);
    }
}

/// Non-finite zone inputs keep their exact outcomes: a non-finite zone
/// temperature (the only input that can make the guarded zone wet-bulb
/// non-finite) fails with the original wet-bulb error before any solve,
/// while non-finite humidity and pressure fail or succeed downstream in
/// `calculate_shr` exactly as before the reuse.
#[test]
fn non_finite_zone_inputs_keep_the_wet_bulb_error_contract() {
    let run_direct =
        |zero_fan_heat: bool, zone_temp_c: f64, humidity_ratio: f64, pressure_kpa: f64| {
            let cfg = ac_config_with(|typed| {
                if zero_fan_heat {
                    typed.fan_power_w = Some(0.0);
                }
            });
            let mut environment = env(zone_temp_c, humidity_ratio, 19.0, 35.0);
            environment.weather.pressure_kpa = pressure_kpa;
            let mut core = CoolingCore::new(cfg.clone(), false);
            core.init(&cfg, &environment).unwrap();
            core.operating_mode = OperatingMode::Cooling;
            core.hvac.runtime.duty_cycle = 1.0;
            core.calculate_performance(&environment, 15.0)
        };

    // Exercise both the fan-heated solve and the zero-fan-heat reuse. The
    // latter must preserve the same outcomes without calling the coil
    // wet-bulb solver at the zone dry-bulb.
    for zero_fan_heat in [false, true] {
        for &zone_temp_c in &[f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = run_direct(zero_fan_heat, zone_temp_c, 0.010, 101.325)
                .err()
                .expect("a non-finite zone temperature must fail the wet-bulb guard");
            assert_eq!(
                err.to_string(),
                "equipment error: zone ZoneId(1) wet_bulb_c must be finite before HVAC \
                 cooling step",
                "zero_fan_heat={zero_fan_heat}, zone temperature {zone_temp_c}"
            );
        }
        // Non-finite humidity clamps to the solver's minimum, so the step
        // succeeds, except a saturated +inf humidity, which fails the coil
        // solve. Non-finite pressure fails the coil solve only at +inf (the
        // -inf and NaN degenerate solves stay finite), never at the wet-bulb
        // guard. Every outcome below is the always-solve baseline's.
        assert!(run_direct(zero_fan_heat, 26.0, f64::NAN, 101.325).is_ok());
        assert!(run_direct(zero_fan_heat, 26.0, f64::NEG_INFINITY, 101.325).is_ok());
        assert!(run_direct(zero_fan_heat, 26.0, 0.010, f64::NAN).is_ok());
        assert!(run_direct(zero_fan_heat, 26.0, 0.010, f64::NEG_INFINITY).is_ok());
        let err = run_direct(zero_fan_heat, 26.0, f64::INFINITY, 101.325)
            .err()
            .expect("a saturated +inf humidity must fail the coil solve");
        assert_eq!(
            err.to_string(),
            "equipment error: calculate_shr failed to converge after 50 iterations \
             (err=NaN)",
            "zero_fan_heat={zero_fan_heat}, +inf humidity"
        );
        let err = run_direct(zero_fan_heat, 26.0, 0.010, f64::INFINITY)
            .err()
            .expect("a +inf pressure must fail the coil solve");
        assert_eq!(
            err.to_string(),
            "equipment error: calculate_shr failed to converge after 50 iterations \
             (err=NaN)",
            "zero_fan_heat={zero_fan_heat}, +inf pressure"
        );
    }
}
