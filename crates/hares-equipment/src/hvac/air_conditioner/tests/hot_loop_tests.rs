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
    0x40072bd961369f2e,
    0x3ff0000000000000,
    0x4094d1af6f6b7585,
    0x4044c1d78bfe7498,
    0x402bb9921480a132,
    0x4027d142f381db8a,
    0x3fc18a79f1c99beb,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0add37333cf916e,
    0xc0a87ba06d0e5a96,
    0xc086ab6893c4c2a8,
    0x409577be2bcb692a,
    0x4079c2671e384280,
    0xc0a828990ede60c4,
    0xc086ab6893c4c2a8,
    0xbf33024e2d4f8a41,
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
    0x40072bd961369f2e,
    0x3ff0000000000000,
    0x4094d1af6f6b7585,
    0x4044c1d78bfe7498,
    0x402bb9921480a132,
    0x4027d142f381db8a,
    0x3fc18a79f1c99beb,
    0x0000000000000000,
    0x3fe70a3d70a3d70a,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0add37333cf916e,
    0xc0a87ba06d0e5a96,
    0xc086ab6893c4c2a8,
    0x409577be2bcb692a,
    0x4079c2671e384280,
    0xc0a828990ede60c4,
    0xc086ab6893c4c2a8,
    0xbf33024e2d4f8a41,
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
    0x4006f4b32cafd5d4,
    0x3ff0000000000000,
    0x409edf2dda80e31a,
    0x4066c5ebb33524fa,
    0x402a8ec1cd04ab5f,
    0x4026ddbcc4948e08,
    0x3fc1b4069cfcc23e,
    0x0000000000000000,
    0x3fdefafa04f52609,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0b56f52c1c609d8,
    0xc0b11e2f5d99a928,
    0xc0941d4b07182760,
    0x40a0dbf5a873c3dd,
    0x40853c2e0dc02199,
    0xc0b0680000000000,
    0xc0941d4b07182760,
    0xbf40ddd01fc5d344,
];

const VARIABLE_IDEAL_RESELECT_MOVES_CAPACITY_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400ea85b9e30f566,
    0x3ff0000000000000,
    0x4099cda523cfec7e,
    0x4068079da348bdf1,
    0x402bf5f39642e292,
    0x4028023f50a63e38,
    0x3fc181f909b5800d,
    0x4000000000000000,
    0x3fd16011ffc7a966,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0b7f84f67d122f0,
    0xc0b4483ced1a45ef,
    0xc091c13d9f448bc4,
    0x409cce98d839043c,
    0x408274dd00aa22e2,
    0xc0b387ffffffffff,
    0xc091c13d9f448bc4,
    0xbf3dc6997775ba19,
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
            SpeedControlMode::MultiSpeedInterpolated => Some((1, 0.0)),
            SpeedControlMode::VariableSpeedIdeal => None,
        };
        // At 24.375 C the thermostat calls for cooling; the interpolated
        // unit runs a solver-driven interior bracket request while every
        // other mode exercises its own full-duty starved fallback.
        let zone_temp_c = if label == "multi_speed_interpolated" {
            24.375
        } else {
            26.0
        };
        let ideal_capacity_w = if label == "multi_speed_interpolated" {
            Some(-4_200.0)
        } else {
            None
        };
        let snapshot = run_cooling_step(
            &two_stage,
            &env(zone_temp_c, 0.010, 19.0, 35.0),
            mode,
            false,
            expected_initial_selection,
            ideal_capacity_w,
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
    0x409f400000000000,
    0x4074c1d78bfe7498,
    0x402a103cc72d1c93,
    0x402642b793423e32,
    0x3fc1b0ba22b1f5ed,
    0x4008000000000000,
    0x0000000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0bdf3e2874018b6,
    0xc0b7ad16c7d2394a,
    0xc09e4ba4e0b71ad8,
    0x40a2383af17fce93,
    0x40881c69c640e58a,
    0xc0b660f94f125200,
    0xc09e4ba4e0b71ad8,
    0xbf49674df0aeb954,
];

const VARIABLE_IDEAL_RESELECT_MOVES_DB_GOLDEN: [u64; STEP_SNAPSHOT_LEN] = [
    0x0000000000000000,
    0x0000000000000000,
    0x400ea8f1d60e19ad,
    0x3ff0000000000000,
    0x40910b2cdd35f19d,
    0x4060322f9aab018f,
    0x402bf57a71010092,
    0x402801dbb262f6f8,
    0x3fc1820970f0ba80,
    0x3ff0000000000000,
    0x3fc497544da994b3,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0x3ff0000000000000,
    0xc0afa5c818856c83,
    0xc0aacb22f9aab019,
    0xc08777206215b20c,
    0x40931172d08b51cf,
    0x4078793f3f2a6f0e,
    0xc0a9c80000000000,
    0xc08777206215b20c,
    0xbf33ad20ca56cfe6,
];

/// The ideal variable-speed path solves its net-sensible request into an
/// exact bracket root and evaluates every stage coil once, and each resulting
/// step snapshot must stay bit-for-bit on the always-solve wet-bulb baseline.
/// The scenarios cover a moved-capacity default fan, a request matching the
/// initial operating point so the dry-bulb is reused, and a high explicit fan
/// where the reselected stage's cubic fan shaft heat moves the entering
/// dry-bulb and takes the iterative wet-bulb solve.
#[test]
fn variable_speed_ideal_reselection_golden_parity() {
    #[derive(Clone, Copy)]
    enum RequestScenario {
        Fixed(f64),
        InitialOperatingPoint,
    }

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
    // The unified 60 s control pass selects the top stage at full duty;
    // the net-sensible request matching that operating point canonicalizes to
    // the same top-stage operating point without moving the entering dry-bulb.
    let preserve_zone_c = 24.0 - hares_types::MIN_THERMOSTAT_BAND_C * 0.2 + 0.25;
    let preserve_initial_selection = Some((3, 0.0));
    let reselects = &[
        (
            "variable_ideal_reselect_moves_capacity",
            &variable,
            false,
            26.0,
            None,
            RequestScenario::Fixed(-5_000.0),
            true,
            &VARIABLE_IDEAL_RESELECT_MOVES_CAPACITY_GOLDEN,
        ),
        (
            "variable_ideal_reselect_preserves",
            &variable,
            true,
            preserve_zone_c,
            preserve_initial_selection,
            RequestScenario::InitialOperatingPoint,
            false,
            &VARIABLE_IDEAL_RESELECT_PRESERVES_GOLDEN,
        ),
        (
            "variable_ideal_reselect_moves_dry_bulb",
            &variable_high_fan,
            false,
            26.0,
            None,
            RequestScenario::Fixed(-3_300.0),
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
        request_scenario,
        expect_moved_dry_bulb,
        golden,
    ) in reselects
    {
        let environment = env(zone_temp_c, 0.010, 19.0, 35.0);
        let ideal_capacity_w = match request_scenario {
            RequestScenario::Fixed(capacity_w) => Some(capacity_w),
            RequestScenario::InitialOperatingPoint => {
                let (speed_index, speed_frac) =
                    expected_initial_selection.expect("initial operating point selection");
                let mut operating_point = AirConditioner::new(cfg.clone());
                operating_point.init(cfg, &environment).unwrap();
                operating_point.core.hvac.config.speed_control_mode =
                    SpeedControlMode::VariableSpeedIdeal;
                if identity_curves {
                    operating_point.core.hvac.config.biquadratic_coeffs =
                        vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 8];
                }
                let stages = super::independent_ideal_stages(&environment, &operating_point.core);
                let low = stages[speed_index.min(stages.len() - 1)];
                let high = stages[(speed_index + 1).min(stages.len() - 1)];
                let capacity_w = (1.0 - speed_frac) * low.capacity_w + speed_frac * high.capacity_w;
                let shr = (1.0 - speed_frac) * low.shr + speed_frac * high.shr;
                let fan_w = (1.0 - speed_frac) * low.blower_fan_w + speed_frac * high.blower_fan_w;
                let max_capacity_w = stages
                    .iter()
                    .map(|stage| stage.capacity_w)
                    .fold(0.0_f64, f64::max);
                let net_sensible_w =
                    super::independent_delivery_w(capacity_w.min(max_capacity_w), shr, 0.0, fan_w);
                Some(-net_sensible_w)
            }
        };
        let snapshot = run_cooling_step(
            cfg,
            &environment,
            SpeedControlMode::VariableSpeedIdeal,
            identity_curves,
            expected_initial_selection,
            ideal_capacity_w,
        )
        .expect("cooling step must succeed");

        // Verify whether the reselected stage moved the fan-warmed coil
        // entering dry-bulb relative to the initial control selection so a
        // future re-baseline cannot silently fold the moving branch back into
        // the preserving branch.
        let mut branch_check = AirConditioner::new(cfg.clone());
        branch_check.init(cfg, &environment).unwrap();
        branch_check.core.hvac.config.speed_control_mode = SpeedControlMode::VariableSpeedIdeal;
        if identity_curves {
            branch_check.core.hvac.config.biquadratic_coeffs =
                vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 8];
        }
        branch_check.core.hvac.runtime.duty_cycle = 1.0;
        if let Some((speed_index, speed_frac)) = expected_initial_selection {
            branch_check.core.hvac.runtime.last_speed_index = speed_index;
            branch_check.core.hvac.runtime.last_speed_frac = speed_frac;
        }
        branch_check.update_control(&environment);
        let zone = super::super::lookup_zone(
            &environment,
            branch_check.core.hvac.config.served_zone().unwrap(),
        )
        .unwrap();
        let initial_selection = crate::hvac::SpeedSelection {
            speed_index: branch_check.core.hvac.runtime.last_speed_index,
            speed_frac: branch_check.core.hvac.runtime.last_speed_frac,
            part_load_ratio: 1.0,
        };
        let initial_cap = branch_check.core.variable_speed_point(initial_selection).0;
        let (_, initial_db) =
            branch_check
                .core
                .coil_entering_flow_and_db(initial_cap, zone, &environment);
        branch_check
            .apply_control(&ControlSignal::IdealCapacity {
                capacity_w: ideal_capacity_w.expect("reselection scenarios supply a request"),
                degraded: false,
            })
            .unwrap();
        let mut ports = PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        branch_check
            .step(&environment, Duration::from_secs(60), &mut ports)
            .unwrap();
        let reselected_selection = crate::hvac::SpeedSelection {
            speed_index: branch_check.core.hvac.runtime.last_speed_index,
            speed_frac: branch_check.core.hvac.runtime.last_speed_frac,
            part_load_ratio: 1.0,
        };
        let reselected_cap = branch_check
            .core
            .variable_speed_point(reselected_selection)
            .0;
        let (_, reselected_db) =
            branch_check
                .core
                .coil_entering_flow_and_db(reselected_cap, zone, &environment);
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
