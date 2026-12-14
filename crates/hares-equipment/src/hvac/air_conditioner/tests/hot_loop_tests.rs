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
    0x400742cbd3d9edb9,
    0x3ff0000000000000,
    0x40a4d30cd8a6bcb9,
    0x4074c1d78bfe7498,
    0x402c22687554e231,
    0x402826480fa74031,
    0x3fc17bb22bf2ab3f,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bcfa34dd1b51bc,
    0xc0b906c29be2f8fa,
    0xc094fe3ee7e10030,
    0x40a76b47ca268b4c,
    0x408e2d4e1858c1b8,
    0xc0b7baa5232311b0,
    0xc094fe3ee7e10030,
    0xbf419a7105a2e4a7,
];

const DUCTLESS_FIXED_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400724706b9100ce,
    0x3ff0000000000000,
    0x40a4d1300703d168,
    0x0000000000000000,
    0x402b96622db1349c,
    0x4027b4adab6ac193,
    0x3fc18f69fa0fc283,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0be1c1dfa6910b5,
    0xc0b84d65b9f3adec,
    0xc0973ae101d58b24,
    0x40a4d1300703d168,
    0x40884962b2d9c9a7,
    0xc0b84d65b9f3adec,
    0xc0973ae101d58b24,
    0xbf437a9be5e5688d,
];

const DUCTED_NEGATIVE_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4008ea2f9e9148ab,
    0x3ff0000000000000,
    0x40a452018d2d6924,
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
    0xc0be5850abfbd00e,
    0xc0bfa46e24bbb758,
    0x8000000000000000,
    0x40a6ea3c7ead37b7,
    0x408d96c0eaf5e035,
    0xc0be5850abfbd00e,
    0x0000000000000000,
    0x0000000000000000,
];

const DUCTLESS_NEGATIVE_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x40093b51da1a9dfb,
    0x3ff0000000000000,
    0x40a445d5e1270353,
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
    0xc0bff8476a5f34a6,
    0xc0bff8476a5f34a6,
    0x8000000000000000,
    0x40a445d5e1270353,
    0x4087a6cedc02d939,
    0xc0bff8476a5f34a6,
    0x0000000000000000,
    0x0000000000000000,
];

const DUCTED_SIGNED_ZERO_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4008ea2f9e9148ab,
    0x3ff0000000000000,
    0x40a452018d2d6924,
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
    0xc0be5850abfbd00e,
    0xc0bfa46e24bbb758,
    0x8000000000000000,
    0x40a6ea3c7ead37b7,
    0x408d96c0eaf5e035,
    0xc0be5850abfbd00e,
    0x0000000000000000,
    0x0000000000000000,
];

const DUCTLESS_SIGNED_ZERO_HUMIDITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x40093b51da1a9dfb,
    0x3ff0000000000000,
    0x40a445d5e1270353,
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
    0xc0bff8476a5f34a6,
    0xc0bff8476a5f34a6,
    0x8000000000000000,
    0x40a445d5e1270353,
    0x4087a6cedc02d939,
    0xc0bff8476a5f34a6,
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
    0x400742cbd3d9edb9,
    0x3ff0000000000000,
    0x4094d30cd8a6bcb9,
    0x4064c1d78bfe7498,
    0x402c22687554e231,
    0x402826480fa74031,
    0x3fc17bb22bf2ab3f,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0acfa34dd1b51bc,
    0xc0a906c29be2f8fa,
    0xc084fe3ee7e10030,
    0x40976b47ca268b4c,
    0x407e2d4e1858c1b8,
    0xc0a7baa5232311b0,
    0xc084fe3ee7e10030,
    0xbf319a7105a2e4a7,
];

const TWO_SPEED_SETPOINT_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400742cbd3d9edb9,
    0x3ff0000000000000,
    0x40a4d30cd8a6bcb9,
    0x4074c1d78bfe7498,
    0x402c22687554e231,
    0x402826480fa74031,
    0x3fc17bb22bf2ab3f,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bcfa34dd1b51bc,
    0xc0b906c29be2f8fa,
    0xc094fe3ee7e10030,
    0x40a76b47ca268b4c,
    0x408e2d4e1858c1b8,
    0xc0b7baa5232311b0,
    0xc094fe3ee7e10030,
    0xbf419a7105a2e4a7,
];

const TWO_SPEED_TIME_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400742cbd3d9edb9,
    0x3ff0000000000000,
    0x4094d30cd8a6bcb9,
    0x4064c1d78bfe7498,
    0x402c22687554e231,
    0x402826480fa74031,
    0x3fc17bb22bf2ab3f,
    0x0000000000000000,
    0x3fe70a3d70a3d70a,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0acfa34dd1b51bc,
    0xc0a906c29be2f8fa,
    0xc084fe3ee7e10030,
    0x40976b47ca268b4c,
    0x407e2d4e1858c1b8,
    0xc0a7baa5232311b0,
    0xc084fe3ee7e10030,
    0xbf319a7105a2e4a7,
];

const TWO_SPEED_ALTERNATING_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400742cbd3d9edb9,
    0x3ff0000000000000,
    0x40a4d30cd8a6bcb9,
    0x4074c1d78bfe7498,
    0x402c22687554e231,
    0x402826480fa74031,
    0x3fc17bb22bf2ab3f,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bcfa34dd1b51bc,
    0xc0b906c29be2f8fa,
    0xc094fe3ee7e10030,
    0x40a76b47ca268b4c,
    0x408e2d4e1858c1b8,
    0xc0b7baa5232311b0,
    0xc094fe3ee7e10030,
    0xbf419a7105a2e4a7,
];

const MULTI_SPEED_INTERPOLATED_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x4006fb8a5ea599f9,
    0x3ff0000000000000,
    0x409f34d92673dd57,
    0x406f22c351fdaee4,
    0x402ac66ce269f83c,
    0x40270b42a0590eab,
    0x3fc1ac5bf4fb3466,
    0x0000000000000000,
    0x3fe0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0b5708ca75a89e1,
    0xc0b170b674dac40b,
    0xc093e3b1343ecd34,
    0x40a18c98c859c99a,
    0x40869d78ab1eed46,
    0xc0b077a05a4ad694,
    0xc093e3b1343ecd34,
    0xbf40ad8360693317,
];

const VARIABLE_IDEAL_RESELECT_MOVES_CAPACITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400eb454bb7bd367,
    0x3ff0000000000000,
    0x40945af9fb7ea4c1,
    0x406ac84927c25703,
    0x402c22687554e232,
    0x402826480fa74031,
    0x3fc17bb22bf2ab3e,
    0x3ff0000000000000,
    0x3fe293c492f8113a,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0b2b1bdb6c1ed48,
    0xc0b02538de72a34f,
    0xc08b16390c6ae588,
    0x4097b4032076efa1,
    0x407f564a69e5502b,
    0xc0ae9ded2a69212e,
    0xc08b16390c6ae588,
    0xbf36b6859c385568,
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
    0x402a103cc72d1c93,
    0x402642b793423e32,
    0x3fc1b0ba22b1f5ed,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0adf3e2874018b6,
    0xc0a7ad16c7d2394a,
    0xc08e4ba4e0b71ad8,
    0x4092383af17fce93,
    0x40781c69c640e58a,
    0xc0a660f94f125200,
    0xc08e4ba4e0b71ad8,
    0xbf39674df0aeb954,
];

const VARIABLE_IDEAL_RESELECT_MOVES_DB_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400eea5a79a8cbae,
    0x3ff0000000000000,
    0x408aaf8987a30760,
    0x4073d0dc56e55319,
    0x402ccfe55dfcf6e0,
    0x4028b2833df7f1a0,
    0x3fc16302331b732a,
    0x0000000000000000,
    0x3fe61c4aa7a6c640,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0a74de47523559d,
    0xc0a5ef585367b786,
    0xc07ec53d64c243d0,
    0x40924bfbd98ad876,
    0x407acbfc6c400480,
    0xc0a3753cc88b0d23,
    0xc07ec53d64c243d0,
    0xbf29cd43fdb2bd20,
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
            false,
            &VARIABLE_IDEAL_RESELECT_MOVES_CAPACITY_GOLDEN,
        ),
        (
            "variable_ideal_reselect_preserves",
            &variable,
            true,
            preserve_zone_c,
            Some((0, 1.0)),
            Some(-4_000.0),
            false,
            &VARIABLE_IDEAL_RESELECT_PRESERVES_GOLDEN,
        ),
        (
            "variable_ideal_reselect_moves_dry_bulb",
            &variable_high_fan,
            false,
            26.0,
            None,
            Some(-3_300.0),
            true,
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
        expect_moved_dry_bulb,
        golden,
    ) in reselects
    {
        let environment = env(zone_temp_c, 0.010, 19.0, 35.0);
        let snapshot = run_cooling_step(
            cfg,
            &environment,
            SpeedControlMode::VariableSpeedIdeal,
            identity_curves,
            expected_initial_selection,
            ideal_capacity_w,
        )
        .expect("cooling step must succeed");

        // Verify directly whether the reselected stage moved the fan-warmed
        // coil entering dry-bulb relative to the initial control selection so
        // a future re-baseline cannot silently fold the moving branch back
        // into the preserving branch.
        let mut eq = AirConditioner::new(cfg.clone());
        eq.init(cfg, &environment).unwrap();
        eq.core.hvac.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        if identity_curves {
            eq.core.hvac.config.biquadratic_coeffs = vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 8];
        }
        eq.core.hvac.runtime.duty_cycle = 1.0;
        if let Some((speed_index, speed_frac)) = expected_initial_selection {
            eq.core.hvac.runtime.last_speed_index = speed_index;
            eq.core.hvac.runtime.last_speed_frac = speed_frac;
        }
        eq.update_control(&environment);
        let initial_cap = eq
            .core
            .variable_speed_point(crate::hvac::SpeedSelection {
                speed_index: eq.core.hvac.runtime.last_speed_index,
                speed_frac: eq.core.hvac.runtime.last_speed_frac,
                part_load_ratio: 1.0,
            })
            .0;
        let airflow_m3_s_per_w = eq.core.hvac.config.airflow_m3_s_per_w;
        let fan_power_w_per_m3_s = eq.core.hvac.config.fan_power_w_per_m3_s;
        let entering_db = |stage_cap_w: f64| {
            let flow = stage_cap_w.max(0.0) * airflow_m3_s_per_w;
            let fan_w = fan_power_w_per_m3_s * flow;
            let rho = hares_physics::air_properties::moist_air_density_kg_m3(
                environment.weather.pressure_kpa * 1000.0,
                zone_temp_c,
                0.010,
            );
            let mfr = flow * rho;
            zone_temp_c
                + fan_w
                    / (mfr * hares_physics::psychrometrics::SPECIFIC_HEAT_DRY_AIR_KJ_KG_K * 1000.0)
        };
        let initial_db = entering_db(initial_cap);
        let initial_wb = hares_physics::psychrometrics::wet_bulb_from_humidity_ratio(
            initial_db,
            0.010,
            environment.weather.pressure_kpa * 1000.0,
        );
        let (reselection, _) = eq.core.select_curve_corrected_cooling_bracket(
            ideal_capacity_w.expect("reselection scenarios supply an ideal capacity"),
            initial_wb,
            35.0,
        );
        let reselected_cap = eq.core.variable_speed_point(reselection).0;
        let reselected_db = entering_db(reselected_cap);
        let moved_dry_bulb = reselected_db.to_bits() != initial_db.to_bits();
        assert_eq!(
            moved_dry_bulb,
            expect_moved_dry_bulb,
            "{label}: expected reselected coil entering dry-bulb moved={expect_moved_dry_bulb} \
             (initial_cap={initial_cap}, initial_db={:#018x}, reselected_cap={reselected_cap}, reselected_db={:#018x})",
            initial_db.to_bits(),
            reselected_db.to_bits()
        );

        assert_step_matches_golden(&snapshot, golden, label);
    }
}

/// Non-finite zone inputs fail closed at the zone wet-bulb guard before any
/// coil solve, identically for the fan-heated solve and the zero-fan-heat
/// reuse.
#[test]
fn non_finite_zone_inputs_keep_the_wet_bulb_error_contract() {
    const GUARD_ERROR: &str =
        "equipment error: zone ZoneId(1) wet_bulb_c must be finite before HVAC cooling step";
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

    let non_finite = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY];
    for zero_fan_heat in [false, true] {
        for &zone_temp_c in &non_finite {
            let err = run_direct(zero_fan_heat, zone_temp_c, 0.010, 101.325)
                .err()
                .expect("a non-finite zone temperature must fail the wet-bulb guard");
            assert_eq!(
                err.to_string(),
                GUARD_ERROR,
                "zero_fan_heat={zero_fan_heat}, zone temperature {zone_temp_c}"
            );
        }
        for &humidity_ratio in &non_finite {
            let err = run_direct(zero_fan_heat, 26.0, humidity_ratio, 101.325)
                .err()
                .expect("a non-finite humidity ratio must fail the wet-bulb guard");
            assert_eq!(
                err.to_string(),
                GUARD_ERROR,
                "zero_fan_heat={zero_fan_heat}, humidity ratio {humidity_ratio}"
            );
        }
        for &pressure_kpa in &non_finite {
            let err = run_direct(zero_fan_heat, 26.0, 0.010, pressure_kpa)
                .err()
                .expect("a non-finite pressure must fail the wet-bulb guard");
            assert_eq!(
                err.to_string(),
                GUARD_ERROR,
                "zero_fan_heat={zero_fan_heat}, pressure {pressure_kpa} kPa"
            );
        }
    }
}
