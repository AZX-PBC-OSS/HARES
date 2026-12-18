use super::*;

#[test]
fn ev_config_round_trips_via_equipment_config() {
    let cfg = minimal_ev_config();
    let ec =
        crate::EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg.clone())
            .unwrap();
    assert!(ec.is_typed());
    let recovered: EvConfig = ec.typed().unwrap();
    assert_eq!(recovered.capacity_j, cfg.capacity_j);
}

/// A pre-1547 EV checkpoint (format v9, before the layer's state existed)
/// is refused with the typed version-mismatch error naming both versions:
/// the layer's state is checkpointed, never re-derived from a save that
/// predates it.
#[test]
fn a_pre_der1547_checkpoint_is_refused_not_migrated() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    let mut blob = ev.save_state().expect("the state saves");
    blob[..4].copy_from_slice(&9u32.to_le_bytes());
    let err = ev.load_state(&blob).expect_err("a v9 blob is refused");
    let msg = err.to_string();
    assert!(msg.contains("blob=9"), "{msg}");
    assert!(
        msg.contains(&format!("expected={}", Ev::checkpoint_version())),
        "{msg}"
    );
}

/// The F8-class defect's EV face: a sustained 0.6 pu sag sits inside
/// UV1's band (0.45 <= V < 0.70); the Category II default clearing time
/// is 10 s, so a 900 s timestep reaches it and the export inverter is
/// tripped for the step. The charge leg is the vehicle's load-side
/// behavior and is not the DER function: it is untouched by the layer.
/// The pre-1547 model exported through the sag unchanged.
#[test]
fn witness_der1547_ev_export_trips_on_a_sustained_06pu_sag_and_charge_is_load_side() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::minutes(15), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(0.0),
        "the 0.6 pu sag trips the configured export inverter (UV1: 10 s window)"
    );
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIP_REASON),
        Some(2.0),
        "uv1"
    );

    // The charge leg is load-side: a charging EV keeps charging through
    // the sag (the DER layer governs the export function only).
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 7200.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::minutes(15), &mut ports)
        .expect("step");
    assert!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) > 1.0,
        "the charge leg is the vehicle's load-side behavior, not the DER \
         function: it continues through the sag"
    );

    // The exclusion's over-frequency face: the same charge step at 61.5 Hz
    // delivers the same port power with the layer configured as without it.
    // The frequency-Watt function governs the export inverter, not the
    // vehicle's load, so a configured layer curtails nothing here.
    let mut hi_f = sample_env();
    hi_f.grid.frequency_hz = 61.5;
    let mut charged_w = Vec::new();
    for settings in [Some(cat2_settings()), None] {
        let config = v2g_config_with_der1547(settings);
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).expect("init");
        ev.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 7200.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect("setpoint");
        let mut ports = PortSlots::default();
        ev.step(&hi_f, Duration::minutes(15), &mut ports)
            .expect("step");
        assert_eq!(
            ev.telemetry().get(tk::DER1547_TRIPPED),
            Some(0.0),
            "the charge leg is no DER function: no trip"
        );
        charged_w.push(ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0));
    }
    assert!(
        charged_w[0] > 1.0,
        "the charge leg keeps charging through an over-frequency excursion"
    );
    assert_eq!(
        charged_w[0], charged_w[1],
        "the configured layer changes nothing on the charge leg: the \
         unconfigured twin delivers the same port power"
    );

    // The unconfigured layer's EV face: the pre-1547 behavior, warned and
    // counted.
    let config = v2g_config_with_der1547(None);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::minutes(15), &mut ports)
        .expect("step");
    assert!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) < -0.1,
        "unconfigured: the pre-1547 pinned-source behavior"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_UNCONFIGURED_EXCURSIONS),
        Some(1.0)
    );
}

/// An unavailable step does not step the export layer: the row-zeroing
/// convention (a Vacancy or a Power Outage period) leaves the vehicle
/// idle for the step, so an excursion there cannot trip the inverter and
/// no timer advances; the channels read the run state (the unconfigured
/// layer's contract is the same shape). The charge leg is load-side and
/// zeroed with the rest of the vehicle's rows. The window carried into
/// the idle step is part-spent, so the freeze is distinguishable from a
/// reset (zero) and from a stepped advance (a trip): the export returns
/// into the same disturbance and completes the window where it stopped.
#[test]
fn an_unavailable_step_neither_trips_nor_advances_the_export_layer() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // Five seconds into UV1's 10 s window: the disturbance runs and the
    // layer holds a part-spent window.
    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::from_secs(5), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(0.0),
        "5 s is inside the 10 s window"
    );
    assert_eq!(ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S), Some(5.0));

    // The unavailable step: the sag still holds, but the vehicle's rows
    // are zeroed and the export function does not conduct, so nothing
    // trips and the part-spent window stands where it was.
    let mut idle = sag.clone();
    idle.unavailable_periods.power_outage = true;
    let mut ports = PortSlots::default();
    ev.step(&idle, Duration::from_secs(900), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(0.0),
        "the idle vehicle's export function is not conducting: no trip"
    );
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
    assert_eq!(
        ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
        Some(5.0),
        "the idle step freezes the window: not stepped, not reset"
    );

    // The export returns into the same disturbance: the window resumes
    // from the frozen 5 s and its next 5 s completes UV1's 10 s.
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::from_secs(5), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the resumed window completes on the step that reaches 10 s"
    );
    assert_eq!(ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S), Some(10.0));
}

/// An unavailable step clears the droop anchor as an idle export leg
/// does: the layer is not stepped there, and an anchor held across a step
/// the inverter did not conduct would let the next excursion ramp from an
/// output the export no longer delivers. The control is the anchor the
/// step before the idle one latched: a stale 0.6 pu against the 0.4 pu
/// the returning export delivers.
#[test]
fn an_unavailable_step_clears_the_droop_anchor() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // 60.536 Hz is 0.5 Hz beyond the deadband edge: the first excursion
    // latches the anchor at the 0.6 pu the 3000 W export delivers and
    // sheds 1/6 pu.
    let mut hi_f = sample_env();
    hi_f.grid.frequency_hz = 60.536;
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    let mut ports = PortSlots::default();
    ev.step(&hi_f, Duration::from_secs(60), &mut ports)
        .expect("step");
    let shed = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    assert!(
        (shed + 2166.6666667).abs() < 1e-6,
        "the excursion sheds 1/6 pu from the 0.6 pu anchor, got {shed} W"
    );

    // The unavailable step at the same frequency: idle, no response, and
    // the anchor does not survive a step the inverter did not conduct.
    let mut idle = hi_f.clone();
    idle.unavailable_periods.power_outage = true;
    let mut ports = PortSlots::default();
    ev.step(&idle, Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
    assert_eq!(
        ev.telemetry().get(tk::DER1547_FW_ADJ_PU),
        Some(0.0),
        "the idle step clears the droop adjustment"
    );

    // A 2 kW export on the same excursion afterwards ramps from its own
    // 0.4 pu: 0.4 - 1/6 = 0.2333 pu = 1166.67 W. A held 0.6 pu anchor
    // would command 2166.67 W, above the pre-disturbance output.
    command_v2g_discharge(&mut ev, 2000.0);
    let mut ports = PortSlots::default();
    ev.step(&hi_f, Duration::from_secs(60), &mut ports)
        .expect("step");
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
    assert!(
        (p_w + 1166.6666667).abs() < 1e-6,
        "the re-latched anchor is the 0.4 pu the export delivers, got {p_w} W"
    );
}

/// An unavailable step holds a latched trip and freezes its enter-service
/// clock, as an idle export leg does: the layer is not stepped there, so
/// the channels read the run state (the latch held, the clock where it
/// stopped), and the clock resumes on the exporting step the period
/// ends. The battery's twin runs its clock through the period: its
/// inverter stays connected, so its layer steps for the trip tables and
/// the return-to-service state machine.
#[test]
fn an_unavailable_step_holds_a_latched_trip_and_its_clock() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // The 10 s UV1 window is reached inside the 60 s sag step.
    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    // The unavailable step with the discharge command still standing:
    // the vehicle's rows are zeroed, the export function does not
    // conduct, and the layer is not stepped: the latch is what publishes
    // and the clock does not accrue the step.
    let mut idle = sag.clone();
    idle.unavailable_periods.power_outage = true;
    let mut ports = PortSlots::default();
    ev.step(&idle, Duration::from_secs(900), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the unavailable step does not clear the latch"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
        Some(0.0),
        "the layer is not stepped: no in-window time accrues"
    );
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));

    // The period ends and the export conducts again on the restored bus:
    // the latched inverter's clock accrues the step inside the windows.
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(
        ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
        Some(60.0),
        "the first exporting step after the period accrues one step"
    );
}

/// The F7 guard on the EV's face: on a utility-outage step the export leg
/// can be the island's source, so the layer is bypassed and the export
/// flows; the layer is never tripped off its own island.
#[test]
fn witness_der1547_ev_island_source_is_never_tripped_off_its_island() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut islanded = sample_env();
    islanded.grid.voltage_pu = 0.0;
    islanded.grid.island_bus_voltage_pu = Some(1.0);
    let mut ports = PortSlots::default();
    ev.step(&islanded, Duration::minutes(15), &mut ports)
        .expect("step");
    assert!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) < -0.1,
        "the island source exports through the outage step"
    );
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
}

/// A latched export inverter has ceased to energize, so it is not an
/// island source: the trip's zero export is what the island gate reads.
/// The stationary battery's gate reads its latch directly; the EV's reads
/// the step's delivery, and a tripped step delivers nothing, so an island
/// founded on the EV would have to run every load on phantom power.
#[test]
fn witness_der1547_a_tripped_ev_is_not_an_island_source() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .expect("step");
    assert!(
        ev.island_source_available(),
        "the delivering export leg can found an island"
    );

    // The 0.6 pu sag trips the inverter: the export is zero from the
    // firing step on, so the gate that reads the delivery closes.
    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::minutes(15), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
    assert!(
        !ev.island_source_available(),
        "a latched inverter cannot hold the bus up"
    );
}

/// The frequency-droop shape on the export leg: 60.536 Hz is 0.5 Hz
/// beyond the 60.036 Hz deadband edge; the 5 percent droop slope is
/// 1/(60 x 0.05) = 1/3 pu of the 5000 W export rating per Hz, so a
/// 3000 W (0.6 pu) export ramps down 1/6 pu = 833.333 W to 2166.667 W.
#[test]
fn witness_der1547_ev_export_over_frequency_droop_reduces_export() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // A normal step first: the droop's pre-disturbance latch takes the
    // running export.
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .expect("step");

    let mut hi_f = sample_env();
    hi_f.grid.frequency_hz = 60.536;
    let mut ports = PortSlots::default();
    ev.step(&hi_f, Duration::minutes(15), &mut ports)
        .expect("step");
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    let expected_w = -(3000.0 - 833.3333333333334);
    assert!(
        (p_w - expected_w).abs() < 1e-6,
        "the droop sheds 1/6 pu of the 5000 W rating: expected \
         {expected_w} W, got {p_w} W"
    );
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
}

/// The EV resolves AS/NZS 4777.2 as energy storage, not as a PV generator:
/// the first over-frequency stage curtails a 0.6 pu discharge linearly to
/// zero at 50.75 Hz instead of following the generation curve toward 52 Hz.
#[test]
fn der1547_as_nzs_storage_response_curtails_v2g_discharge() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let config = v2g_config_with_der1547(Some(settings));
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut high_f = nominal;
    high_f.grid.frequency_hz = 50.5;
    let mut ports = PortSlots::default();
    ev.step(&high_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    let power_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    assert!(
        (power_w + 1500.0).abs() < 1e-6,
        "half of the 3000 W discharge remains at 50.5 Hz, got {power_w} W"
    );
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
}

/// The storage profile also governs an EV that is charging: at f_stop-ch
/// the charge is fully curtailed rather than continuing as an ungoverned
/// load while the grid needs support.
#[test]
fn der1547_as_nzs_storage_response_curtails_ev_charging() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let config = v2g_config_with_der1547(Some(settings));
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    let mut low_f = nominal;
    low_f.grid.frequency_hz = 49.0;
    let mut ports = PortSlots::default();
    ev.step(&low_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(0.0),
        "charging stops at the storage profile's f_stop-ch"
    );
}

/// A storage profile can keep charging after its export function trips.
/// The charge leg's frequency-droop anchor is legitimate live state while
/// the export trip remains latched, so the checkpoint must restore it.
#[test]
fn a_tripped_storage_profile_charge_step_remains_checkpoint_restorable() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let config = v2g_config_with_der1547(Some(settings));
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &nominal).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut sag = nominal.clone();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::from_secs(900), &mut ports)
        .expect("the export trips");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");
    let mut high_f = nominal.clone();
    high_f.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&high_f, Duration::from_secs(60), &mut ports)
        .expect("the load-side charge continues");
    assert!(ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap() > 0.0);
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    let state = ev.save_state().expect("the live state saves");
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &nominal).expect("init");
    restored
        .load_state(&state)
        .expect("a state the live EV produced must restore");
    assert_eq!(restored.save_state().expect("the state saves"), state);
}

/// EN 50549-1 storage uses the Generic curve on the charge leg too: at
/// 49.30 Hz the under-frequency reference removes 0.2 pu from the 3,000 W
/// charge on the fixture's 5,000 W inverter rating.
#[test]
fn der1547_en50549_storage_response_governs_ev_charging() {
    let settings: crate::der1547::Der1547Settings = serde_json::from_value(serde_json::json!({
        "grid_code": "en_50549_1",
        "overrides": {
            "uv1_v": 0.85, "uv1_s": 1.5,
            "uv2_v": 0.50, "uv2_s": 0.2,
            "ov1_v": 1.15, "ov1_s": 1.5,
            "ov2_v": 1.20, "ov2_s": 0.2,
            "uf1_hz": 48.5, "uf1_s": 1.5,
            "uf2_hz": 47.5, "uf2_s": 0.2,
            "of1_hz": 51.5, "of1_s": 1.5,
            "of2_hz": 52.0, "of2_s": 0.2
        }
    }))
    .expect("valid EN 50549-1 settings");
    let config = v2g_config_with_der1547(Some(settings));
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    let mut low_f = nominal;
    low_f.grid.frequency_hz = 49.30;
    let mut ports = PortSlots::default();
    ev.step(&low_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    let power_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    assert!(
        (power_w - 2000.0).abs() < 1e-6,
        "the storage response curtails 1,000 W of charge, got {power_w} W"
    );
}

/// Above the discharge-curtailment stage the same EV storage inverter ramps
/// into charge toward its configured charging capability.
#[test]
fn der1547_as_nzs_storage_response_ramps_ev_from_export_to_charge() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let config = v2g_config_with_der1547(Some(settings));
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut transition = nominal.clone();
    transition.grid.frequency_hz = 50.75;
    let mut ports = PortSlots::default();
    ev.step(&transition, Duration::from_secs(60), &mut ports)
        .expect("transition step");
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));

    let mut stage_two = nominal;
    stage_two.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&stage_two, Duration::from_secs(60), &mut ports)
        .expect("stage-two step");

    let power_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    assert!(
        (power_w - 6900.0).abs() < 1e-6,
        "60% of the 11,500 W charging capability is delivered, got {power_w} W"
    );
}

/// The absorption the stage-two ramp creates on the export leg is accounted
/// on the charge leg: the pack gains `P_ac * eta` DC, not the discharge
/// leg's `P_ac / eta`, so the port energy and the pack energy reconcile.
#[test]
fn der1547_as_nzs_storage_absorption_credits_the_pack_at_the_charger_efficiency() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let config = v2g_config_with_der1547(Some(settings));
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // Settle the latch at the transition, then step into stage two.
    let mut transition = nominal.clone();
    transition.grid.frequency_hz = 50.75;
    let mut ports = PortSlots::default();
    ev.step(&transition, Duration::from_secs(60), &mut ports)
        .expect("transition step");

    let soc_before = ev.telemetry().get(tk::SOC).unwrap();
    // `CAPACITY_KWH` holds the usable capacity in joules.
    let capacity_j = ev.telemetry().get(tk::CAPACITY_KWH).unwrap();
    let mut stage_two = nominal;
    stage_two.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&stage_two, Duration::from_secs(60), &mut ports)
        .expect("stage-two step");

    let soc_after = ev.telemetry().get(tk::SOC).unwrap();
    let charge_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    let implied_eta = (soc_after - soc_before) * capacity_j / (charge_w * 60.0);
    assert!(
        (implied_eta - 0.9).abs() < 1e-6,
        "the pack must gain P_ac * eta: implied efficiency {implied_eta}"
    );
}

/// The storage profile's charge ramp respects the plating cutoff: a pack
/// below `min_charge_temp_c` has a zero deliverable charge bound, so the
/// stage-two ramp cannot force-charge it.
#[test]
fn der1547_as_nzs_storage_charge_ramp_respects_the_plating_cutoff() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let cfg = EvConfig {
        der_1547: Some(settings),
        v2g_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        initial_soc: Some(0.8),
        battery_temp_c: Some(-10.0),
        min_charge_temp_c: Some(0.0),
        ..minimal_ev_config()
    };
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut stage_two = nominal;
    stage_two.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&stage_two, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(0.0),
        "a pack below the plating cutoff absorbs nothing"
    );
}

/// Away charging is supplied by another site, so the home grid's frequency
/// excursion must not curtail it through the EV's home DER profile.
#[test]
fn der1547_as_nzs_storage_response_leaves_away_charging_ungoverned() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let config = v2g_config_with_der1547(Some(settings));
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .expect("disconnect");
    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .expect("plug in away");
    ev.apply_control(&ControlSignal::EvAwayCharge { power_w: 7200.0 })
        .expect("away charge command");

    let mut home_excursion = nominal;
    home_excursion.grid.frequency_hz = 49.0;
    let mut ports = PortSlots::default();
    ev.step(&home_excursion, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(
        ev.telemetry().get(tk::AWAY_CHARGE_POWER_KW),
        Some(7200.0),
        "the away charger delivers its commanded power"
    );
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
}

/// Charge curtailment frees supply for the heater under the ordinary
/// charge-first allocation; it must not leave preconditioning at its
/// previously squeezed allocation after the charge leg reaches zero.
#[test]
fn der1547_as_nzs_charge_curtailment_frees_supply_for_the_heater() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let cfg = EvConfig {
        der_1547: Some(settings),
        v2g_enabled: Some(true),
        initial_soc: Some(0.8),
        battery_temp_c: Some(10.0),
        heater_power_w: Some(2000.0),
        heater_threshold_c: Some(15.0),
        power_limit_w: Some(4000.0),
        ..minimal_ev_config()
    };
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");

    let mut low_f = nominal;
    low_f.grid.frequency_hz = 49.0;
    let mut ports = PortSlots::default();
    ev.step(&low_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(ev.telemetry().get(tk::HEATER_POWER_W), Some(2000.0));
    let power_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    assert!(
        (power_w - 2000.0 / 0.9).abs() < 1e-6,
        "the freed charger supply covers the heater, got {power_w} W"
    );
}

/// Grid-support absorption remains subject to the configured SOC ceiling:
/// a full pack cannot draw charge power while its stored energy stays fixed.
#[test]
fn der1547_as_nzs_storage_charge_ramp_respects_the_soc_ceiling() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let cfg = EvConfig {
        der_1547: Some(settings),
        v2g_enabled: Some(true),
        initial_soc: Some(0.8),
        soc_max: Some(0.8),
        ..minimal_ev_config()
    };
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");

    let mut high_f = nominal;
    high_f.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&high_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
    assert_eq!(ev.telemetry().get(tk::SOC), Some(0.8));
}

/// When frequency response turns an export step into absorption, the charge
/// leg and heater still share the charger's dispatched AC input limit.
#[test]
fn der1547_as_nzs_storage_absorption_shares_the_charger_limit_with_the_heater() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let cfg = EvConfig {
        der_1547: Some(settings),
        v2g_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        initial_soc: Some(0.8),
        battery_temp_c: Some(10.0),
        heater_threshold_c: Some(15.0),
        power_limit_w: Some(4000.0),
        ..minimal_ev_config()
    };
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut high_f = nominal;
    high_f.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&high_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(4000.0),
        "2,400 W of absorption leaves 1,600 W AC for the heater"
    );
}

/// A storage response cannot turn a charge-plus-heater allocation into draw
/// above the operator's total PowerSetpoint.
#[test]
fn der1547_as_nzs_storage_charge_response_respects_the_total_power_setpoint() {
    let settings = crate::der1547::Der1547Settings::from_grid_code(
        crate::der1547::GridCode::AsNzs4777_2RegionA,
    );
    let cfg = EvConfig {
        der_1547: Some(settings),
        v2g_enabled: Some(true),
        initial_soc: Some(0.8),
        battery_temp_c: Some(10.0),
        heater_power_w: Some(2000.0),
        heater_threshold_c: Some(15.0),
        ..minimal_ev_config()
    };
    let config = EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    let mut nominal = sample_env();
    nominal.grid.nominal_frequency_hz = 50.0;
    nominal.grid.frequency_hz = 50.0;
    ev.init(&config, &nominal).expect("init");
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 5000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("charge setpoint");

    let mut high_f = nominal;
    high_f.grid.frequency_hz = 51.5;
    let mut ports = PortSlots::default();
    ev.step(&high_f, Duration::from_secs(60), &mut ports)
        .expect("step");

    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(5000.0),
        "the heater retains its allocation inside the 5,000 W command"
    );
}

/// The frequency-Watt reference cannot inject more than the demand
/// response level allows. The DR fraction is the operator's cap on the
/// delivered export, the same authority the stationary battery's
/// availability input carries (there the layer's up-ramp stops at the
/// deliverable discharge bound); the EV passes its post-DR export as the
/// layer's pre-disturbance output, so the availability input must be the
/// DR-scaled ceiling too, or an under-frequency ramp resurrects the shed
/// watts. A GridEmergency (a full shed) holds zero export through the
/// excursion; a High level caps the ramp at half the rating.
#[test]
fn witness_der1547_ev_droop_cannot_exceed_the_demand_response_cap() {
    for (level, expected_w) in [(DRLevel::High, 2500.0), (DRLevel::GridEmergency, 0.0)] {
        let config = v2g_config_with_der1547(Some(cat2_settings()));
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).expect("init");
        ev.apply_control(&ControlSignal::DemandResponse {
            level,
            duration_s: Some(3600.0),
        })
        .expect("DR accepted");
        command_v2g_discharge(&mut ev, 5000.0);

        // 59.5 Hz is 0.464 Hz below the 59.964 Hz deadband edge: the ramp
        // wants p_pre + 0.464/3 pu. High caps it at half the 5000 W
        // rating; GridEmergency caps it at zero.
        let mut low_f = sample_env();
        low_f.grid.frequency_hz = 59.5;
        let mut ports = PortSlots::default();
        ev.step(&low_f, Duration::from_secs(60), &mut ports)
            .expect("step");
        let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
        assert!(
            (p_w + expected_w).abs() < 1e-6,
            "{level:?}: the DR cap must bind the under-frequency ramp: \
             expected {} W, got {p_w} W",
            -expected_w
        );
    }
}

/// The availability input is the export the delivered power was already
/// under, and below the pack's charge-temperature floor the pack heater
/// spends that energy budget first (the branch `compute_discharge`
/// allocates in). The export budget net of the heater is therefore the
/// droop's availability: without it an under-frequency ramp exports a
/// near-reserve pack's remaining headroom over the top of the heater and
/// lands the SOC below its reserve floor.
///
/// The pack sits just above its V2G reserve. The energy above the floor
/// spread over a 900 s step sustains a couple hundred watts of DC at
/// most (temperature-derated at -5 C, which only lowers it), and the
/// 2000 W heater's priority draw spends all of it. Nothing remains for
/// export, so the reference the layer may command is zero.
#[test]
fn witness_der1547_ev_droop_export_obeys_the_heater_budgeted_ceiling() {
    let cfg = EvConfig {
        der_1547: Some(cat2_settings()),
        v2g_enabled: Some(true),
        v2g_soc_reserve: Some(0.2),
        v2g_max_discharge_w: Some(5000.0),
        capacity_j: 10.0 * 3.6e6,
        initial_soc: Some(0.205),
        battery_temp_c: Some(-5.0),
        min_charge_temp_c: Some(0.0),
        heater_power_w: Some(2000.0),
        heater_threshold_c: Some(0.0),
        ..minimal_ev_config()
    };
    let config =
        crate::EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // 59.5 Hz asks 0.464/3 pu = 773.33 W of up-ramp from the zero export
    // the heater-budgeted pack delivers.
    let mut low_f = sample_env();
    low_f.grid.frequency_hz = 59.5;
    let mut ports = PortSlots::default();
    ev.step(&low_f, Duration::from_secs(900), &mut ports)
        .expect("step");
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
    assert_eq!(
        p_w, 0.0,
        "the heater spends the whole budget: the droop may command no \
         export, got {p_w} W"
    );
    let soc = ev.telemetry().get(tk::SOC).unwrap_or(f64::NAN);
    assert!(
        soc >= 0.2 - 1e-12,
        "the step must not spend the reserve the export ceiling protects, \
         got SOC {soc}"
    );
}

/// The droop's availability input is the resolved leg's own deliverable
/// export, not the pack-wide ceiling the dispatch vote reads. With both
/// legs enabled that ceiling is the tighter of the two (a vote may
/// resolve to either), but the layer is stepped after the leg resolves:
/// the export the droop may not exceed is the conducting leg's budget.
/// An availability borrowed from the smaller sibling binds below the
/// model's own export and turns the frequency-Watt function into a
/// curtailment: an under-frequency step cuts a 5000 W V2G export to the
/// 3000 W V2L rating while the grid asks for more, and an over-frequency
/// step sheds the whole 2000 W gap instead of the droop's share.
#[test]
fn witness_der1547_ev_droop_availability_is_the_resolved_legs_budget() {
    let two_leg_config = || {
        let cfg = EvConfig {
            der_1547: Some(cat2_settings()),
            v2g_enabled: Some(true),
            v2l_enabled: Some(true),
            v2g_soc_reserve: Some(0.2),
            v2g_max_discharge_w: Some(5000.0),
            v2l_max_discharge_w: Some(3000.0),
            initial_soc: Some(0.8),
            ..minimal_ev_config()
        };
        crate::EquipmentConfig::from_typed("EV #1".to_string(), "EV".to_string(), cfg).unwrap()
    };

    // Under-frequency: 59.5 Hz is 0.464 Hz below the 59.964 Hz edge, so
    // the ramp asks 0.154667 pu above the 1.0 pu the V2G leg exports.
    // The leg cannot deliver past its 5000 W rating: the cap binds and
    // the export holds at 5000 W with no adjustment.
    let config = two_leg_config();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 5000.0);
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(900), &mut ports)
        .expect("step");
    assert!(
        (ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) + 5000.0).abs() < 1e-6,
        "the V2G leg exports its rating"
    );
    let mut low_f = sample_env();
    low_f.grid.frequency_hz = 59.5;
    let mut ports = PortSlots::default();
    ev.step(&low_f, Duration::from_secs(900), &mut ports)
        .expect("step");
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
    assert!(
        (p_w + 5000.0).abs() < 1e-6,
        "the up-ramp caps at the V2G leg's 5000 W and never curtails the \
         pre-disturbance export, got {p_w} W"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_FW_ADJ_PU),
        Some(0.0),
        "the cap binds at the leg's own deliverable: no adjustment"
    );

    // Over-frequency: 60.3 Hz is 0.264 Hz beyond the 60.036 Hz edge, so
    // the droop sheds 0.088 pu = 440 W from the 1.0 pu anchor: 4560 W.
    // The 3000 W V2L rating must not bind the V2G leg's reference.
    let config = two_leg_config();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 5000.0);
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(900), &mut ports)
        .expect("step");
    let mut hi_f = sample_env();
    hi_f.grid.frequency_hz = 60.3;
    let mut ports = PortSlots::default();
    ev.step(&hi_f, Duration::from_secs(900), &mut ports)
        .expect("step");
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(f64::NAN);
    assert!(
        (p_w + 4560.0).abs() < 1e-6,
        "the droop sheds its own 440 W from the 1.0 pu anchor: expected \
         -4560 W, got {p_w} W"
    );
}

/// The droop's anchor is the export the deadband crossing sees, not a
/// latch left over from an earlier excursion: the V2G inverter conducts
/// nothing on the idle steps in between (the layer is not stepped while
/// the export leg is off), and a ramp from a stale anchor would export
/// more than the pre-disturbance output on the second excursion, the
/// wrong direction for an over-frequency droop.
#[test]
fn droop_anchor_is_the_deadband_crossing_export_not_a_stale_latch() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");

    // A 3 kW export at nominal frequency, then the excursion: the anchor
    // latches at 0.6 pu of the 5 kW rating.
    command_v2g_discharge(&mut ev, 3000.0);
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .expect("step");
    let mut hi_f = sample_env();
    hi_f.grid.frequency_hz = 60.536;
    let mut ports = PortSlots::default();
    ev.step(&hi_f, Duration::minutes(15), &mut ports)
        .expect("step");
    assert!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) < -1000.0,
        "the excursion step exports the ramped reference"
    );

    // The driver idles the export for a step at nominal frequency: the
    // inverter conducts nothing.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::minutes(15), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));

    // A 2 kW export on a fresh excursion: 0.3 Hz beyond the 60.036 Hz
    // edge at 1/3 pu per Hz is 0.1 pu of ramp, so the reference is
    // 0.4 - 0.1 = 0.3 pu = 1500 W. A stale 0.6 pu anchor would give
    // 0.5 pu = 2500 W, above the pre-disturbance output.
    command_v2g_discharge(&mut ev, 2000.0);
    let mut hi_f = sample_env();
    hi_f.grid.frequency_hz = 60.336;
    let mut ports = PortSlots::default();
    ev.step(&hi_f, Duration::minutes(15), &mut ports)
        .expect("step");
    let p_w = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0);
    assert!(
        (p_w + 1500.0).abs() < 1e-6,
        "the ramp anchors on the 2 kW the export is delivering: expected \
         -1500 W, got {p_w} W"
    );
}

/// The 1547 run state survives a checkpoint round trip: a trip latched
/// before the save still holds after the restore.
#[test]
fn witness_der1547_ev_trip_latch_survives_checkpoint_round_trip() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::minutes(15), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &sample_env()).expect("init");
    restored.load_state(&state).expect("load");

    command_v2g_discharge(&mut restored, 3000.0);
    let mut ports = PortSlots::default();
    restored
        .step(&sag, Duration::minutes(15), &mut ports)
        .expect("step");
    assert_eq!(
        restored.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the latch rode the checkpoint"
    );
    assert_eq!(restored.telemetry().get(tk::ACTIVE_POWER_KW), Some(0.0));
}

/// The channels on the steps the layer does not step: a tripped export
/// leg the driver idles keeps reporting the latch (an idle step cannot
/// clear it), holds the enter-service clock (no in-window time accrues
/// while the export function is not conducting), and reads zero for the
/// droop's adjustment (the idle step clears the anchor, so no stale
/// value survives). The clock resumes from where it stopped when the
/// export returns.
#[test]
fn witness_der1547_ev_idle_steps_hold_the_latch_and_freeze_the_clock() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // The 10 s UV1 window is reached inside the 60 s sag step.
    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S), Some(0.0));

    // The driver idles the export for a nominal step: the layer is not
    // stepped, so the published channels read the run state.
    ev.apply_control(&ControlSignal::PowerSetpoint {
        active_power_w: 0.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .expect("setpoint");
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the idle step keeps the latch reported"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
        Some(0.0),
        "the export leg is its own state: no in-window time accrues idle"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_FW_ADJ_PU),
        Some(0.0),
        "the idle step clears the droop adjustment"
    );

    // The export returns: the clock resumes from the frozen zero.
    command_v2g_discharge(&mut ev, 3000.0);
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(
        ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S),
        Some(60.0),
        "the first exporting step after the idle accrues one step"
    );
}

/// The firing step's ride-through publication: the EV's
/// `der1547_ride_through_s` channel reports the window the firing step
/// reached, as the PV's and the battery's channels do (the step outcome's
/// contract: "the firing step reports the window it reached"). The trip
/// spends the run state's accumulators, so the channel cannot read them
/// on the firing step: a state-based read publishes 0.0 exactly where the
/// other DER classes publish the reached window, and the same telemetry
/// key then means different things per equipment.
#[test]
fn witness_der1547_ev_publishes_the_window_the_firing_step_reached() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // The 10 s UV1 window is reached inside the 60 s sag step: the
    // firing step's channel must carry the 10 s it reached.
    let mut sag = sample_env();
    sag.grid.voltage_pu = 0.6;
    let mut ports = PortSlots::default();
    ev.step(&sag, Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(
        ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
        Some(10.0),
        "the firing step reports the window it reached"
    );

    // The latched step reports no window (the per-disturbance timers are
    // spent) and the enter-service accumulation is its own channel: 60 s
    // inside the windows at nominal.
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S), Some(0.0));
    assert_eq!(ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S), Some(60.0));
}

/// The shared trip channels report the step the inverter actually took.
/// The layer's fail-safe (a non-finite bus voltage or grid frequency
/// trips the inverter, latching like the standard trips) is that step's
/// outcome, so a state-based read would publish "online" for a step the
/// inverter ceased to energize on while the PV and the battery publish
/// the outcome. The EV's channels carry the outcome the step took; the
/// latch, its reason and the enter-service clock remain the run state's
/// on the steps the layer does not step.
#[test]
fn witness_der1547_ev_publishes_the_failsafe_trip_the_step_took() {
    let config = v2g_config_with_der1547(Some(cat2_settings()));
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).expect("init");
    command_v2g_discharge(&mut ev, 3000.0);

    // A poisoned grid reading: the layer's documented fail-safe is a trip
    // with its own code (9, the input-invalid fail-safe), latching like
    // the standard trips (the inverter must not ride a meaningless
    // reading, nor re-energize into a grid the next reading alone
    // vouches for).
    let mut poisoned = sample_env();
    poisoned.grid.frequency_hz = f64::NAN;
    let mut ports = PortSlots::default();
    ev.step(&poisoned, Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(0.0),
        "the fail-safe trip zeroes the export"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_TRIPPED),
        Some(1.0),
        "the step tripped the inverter: the channel reports the step it took"
    );
    assert_eq!(
        ev.telemetry().get(tk::DER1547_RIDE_THROUGH_S),
        Some(0.0),
        "a fail-safe trip reaches no window"
    );

    // The latch holds: the sound step accumulates the enter-service delay
    // (the Category II default 300 s) inside the windows and the export
    // stays de-energized until the procedure completes.
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(1.0));
    assert_eq!(ev.telemetry().get(tk::DER1547_ENTER_SERVICE_S), Some(60.0));
    assert_eq!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW),
        Some(0.0),
        "the latched inverter exports nothing"
    );

    // The procedure completes (four further 60 s steps reach the 300 s
    // delay) and the export resumes on the reconnect step.
    for _ in 0..3 {
        let mut ports = PortSlots::default();
        ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
            .expect("step");
    }
    let mut ports = PortSlots::default();
    ev.step(&sample_env(), Duration::from_secs(60), &mut ports)
        .expect("step");
    assert_eq!(ev.telemetry().get(tk::DER1547_TRIPPED), Some(0.0));
    assert!(
        ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap_or(0.0) < -2900.0,
        "the export resumes through the enter-service procedure"
    );
}

#[test]
fn ev_config_rejects_unknown_fields() {
    use crate::config::ConfigPayload;
    let json = serde_json::json!({
        "capacity_j": 270000000.0,
        "max_charging_power_w": 7200.0,
        "unexpected_key": "bad"
    });
    let ec = crate::EquipmentConfig::with_payload(
        "ev".to_string(),
        "EV".to_string(),
        ConfigPayload::Typed {
            type_name: "EV".to_string(),
            version: 1,
            data: json,
        },
    );
    let result: crate::Result<EvConfig> = ec.typed();
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("unknown field"));
}

#[test]
fn ev_config_validate_rejects_zero_capacity() {
    let mut cfg = minimal_ev_config();
    cfg.capacity_j = 0.0;
    assert!(cfg.validate().is_err());
}

#[test]
fn ev_config_validate_rejects_out_of_range_soc_max() {
    let mut cfg = minimal_ev_config();
    cfg.soc_max = Some(1.5);
    assert!(cfg.validate().is_err());
}

#[test]
fn ev_config_validate_rejects_out_of_range_efficiency() {
    let mut cfg = minimal_ev_config();
    cfg.charging_efficiency = Some(1.5);
    assert!(cfg.validate().is_err());
}

#[test]
fn ev_config_validate_passes_for_valid_config() {
    let cfg = minimal_ev_config();
    assert!(cfg.validate().is_ok());
}

/// `max_charging_power_w` is bounded by the shared AC envelope: the
/// ceiling itself is legal, one watt above it is rejected naming the
/// received value and the ceiling, and zero, negative, and non-finite
/// values are rejected.
#[test]
fn ev_config_validate_enforces_ac_power_envelope() {
    let mut cfg = minimal_ev_config();
    cfg.max_charging_power_w = EV_AC_MAX_CHARGING_POWER_W;
    assert!(
        cfg.validate().is_ok(),
        "the envelope ceiling must be accepted"
    );

    let mut cfg = minimal_ev_config();
    cfg.max_charging_power_w = EV_AC_MAX_CHARGING_POWER_W + 1.0;
    let err = cfg.validate().unwrap_err().to_string();
    assert!(
        err.contains("43651"),
        "the error names the received W value: {err}"
    );
    assert!(err.contains("43650"), "the error names the ceiling: {err}");

    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut cfg = minimal_ev_config();
        cfg.max_charging_power_w = bad;
        assert!(
            cfg.validate().is_err(),
            "must reject max_charging_power_w={bad}"
        );
    }
}

/// A `charging_level` string is validated through the shared parser rather
/// than silently defaulting to L2.
#[test]
fn ev_config_validate_checks_charging_level() {
    for good in ["L1", "Level 1", "1", "L2", "Level 2", "2"] {
        let mut cfg = minimal_ev_config();
        cfg.charging_level = Some(good.to_string());
        assert!(cfg.validate().is_ok(), "{good} must be accepted");
    }
    let mut cfg = minimal_ev_config();
    cfg.charging_level = Some("L3".to_string());
    assert!(
        cfg.validate().is_err(),
        "an unrecognised charging level must be rejected"
    );
}

/// L1 circuit fields fail closed: a current without a voltage has no
/// circuit to size from, an excessive or non-finite current times voltage
/// is rejected, while a voltage without a current and L1 fields on an L2
/// config stay legal (round-trip compatibility).
#[test]
fn ev_config_validate_checks_l1_circuit_fields() {
    let mut cfg = minimal_ev_config();
    cfg.l1_current_a = Some(16.0);
    assert!(
        cfg.validate().is_err(),
        "l1_current_a without l1_voltage_v must be rejected"
    );

    let mut cfg = minimal_ev_config();
    cfg.l1_voltage_v = Some(230.0);
    assert!(
        cfg.validate().is_ok(),
        "a voltage without a current must be accepted"
    );

    let mut cfg = minimal_ev_config();
    cfg.charging_level = Some("L2".to_string());
    cfg.l1_current_a = Some(16.0);
    cfg.l1_voltage_v = Some(230.0);
    assert!(
        cfg.validate().is_ok(),
        "L1 fields on an L2 config must be accepted"
    );

    let mut cfg = minimal_ev_config();
    cfg.l1_current_a = Some(100.0);
    cfg.l1_voltage_v = Some(436.5);
    assert!(
        cfg.validate().is_ok(),
        "an L1 circuit exactly at the AC envelope must be accepted"
    );

    for (current, voltage) in [
        (200.0, 230.0),
        (f64::MAX, 2.0),
        (f64::NAN, 230.0),
        (16.0, f64::NAN),
        (0.0, 120.0),
        (-1.0, 120.0),
        (16.0, 0.0),
        (16.0, -120.0),
        (16.0, f64::INFINITY),
    ] {
        let mut cfg = minimal_ev_config();
        cfg.l1_current_a = Some(current);
        cfg.l1_voltage_v = Some(voltage);
        assert!(
            cfg.validate().is_err(),
            "I={current} V={voltage} must be rejected"
        );
    }
}

/// `power_limit_w` is finite and non-negative: zero is a legal (suspending)
/// limit, negative and non-finite values are rejected.
#[test]
fn ev_config_validate_checks_power_limit() {
    let mut cfg = minimal_ev_config();
    cfg.power_limit_w = Some(0.0);
    assert!(cfg.validate().is_ok(), "a zero power limit is legal");

    for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut cfg = minimal_ev_config();
        cfg.power_limit_w = Some(bad);
        assert!(cfg.validate().is_err(), "must reject power_limit_w={bad}");
    }
}

/// Active-power priority (an apparent-power rating below the active rating)
/// and discharge ratings above the AC charging envelope remain legal.
#[test]
fn ev_config_validate_accepts_active_power_priority_and_large_discharge_ratings() {
    let mut cfg = minimal_ev_config();
    cfg.max_charging_power_w = 7_200.0;
    cfg.charger_capacity_va = Some(5_000.0);
    assert!(
        cfg.validate().is_ok(),
        "charger_capacity_va < max_charging_power_w must be accepted"
    );

    let mut cfg = minimal_ev_config();
    cfg.v2g_enabled = Some(true);
    cfg.v2g_max_discharge_w = Some(50_000.0);
    cfg.v2l_enabled = Some(true);
    cfg.v2l_max_discharge_w = Some(50_000.0);
    assert!(
        cfg.validate().is_ok(),
        "discharge ratings above the AC envelope must be accepted"
    );
}

/// The pack-thermal and topology fields are config-surface boundary
/// inputs: an unphysical value that silently
/// falls through to the physics (a zero thermal mass, a negative
/// resistance, a zero series count) produces NaN temperatures or
/// division-by-zero deep in the step loop instead of a named error at
/// the boundary. Each rule rejects its invalid value, and the paired
/// boundary-legal value passes -- so an inverted comparison or a dropped
/// rule fails loudly here, not silently in a 45-day run.
#[test]
fn ev_config_validate_rejects_invalid_pack_thermal_and_topology_fields() {
    let rejects = |mutate: &dyn Fn(&mut EvConfig)| {
        let mut cfg = minimal_ev_config();
        mutate(&mut cfg);
        cfg.validate()
    };

    // Thermal mass: non-positive and non-finite are both unphysical
    // (zero mass means any heat produces infinite temperature).
    assert!(
        rejects(&|c| c.thermal_mass_j_per_k = Some(0.0)).is_err(),
        "thermal_mass_j_per_k = 0 must be rejected (infinite temperature rise)"
    );
    assert!(
        rejects(&|c| c.thermal_mass_j_per_k = Some(f64::NAN)).is_err(),
        "non-finite thermal_mass_j_per_k must be rejected"
    );
    // Boundary-legal: any positive finite mass passes.
    assert!(rejects(&|c| c.thermal_mass_j_per_k = Some(1.0)).is_ok());

    // UA: negative coupling would heat a pack warmer than ambient;
    // zero (perfect insulation) is a legal pinned test premise.
    assert!(rejects(&|c| c.ua_w_per_k = Some(-0.1)).is_err());
    assert!(rejects(&|c| c.ua_w_per_k = Some(0.0)).is_ok());

    // Heater power: negative power is a fridge, not a heater; zero (no
    // heater) is the explicit heaterless configuration.
    assert!(rejects(&|c| c.heater_power_w = Some(-1.0)).is_err());
    assert!(rejects(&|c| c.heater_power_w = Some(0.0)).is_ok());

    // Topology: zero series/parallel counts collapse the pack voltage and
    // resistance to zero; a non-positive cell resistance breaks the
    // terminal-voltage quadratic (division by R).
    assert!(rejects(&|c| c.n_series = Some(0)).is_err());
    assert!(rejects(&|c| c.n_series = Some(1)).is_ok());
    assert!(rejects(&|c| c.n_parallel = Some(0)).is_err());
    assert!(rejects(&|c| c.n_parallel = Some(1)).is_ok());
    assert!(rejects(&|c| c.cell_resistance_ohm = Some(0.0)).is_err());
    assert!(rejects(&|c| c.cell_resistance_ohm = Some(-0.005)).is_err());
    assert!(
        rejects(&|c| c.cell_resistance_ohm = Some(f64::NAN)).is_err(),
        "non-finite cell_resistance_ohm must be rejected"
    );
    assert!(rejects(&|c| c.cell_resistance_ohm = Some(0.005)).is_ok());
}

#[test]
fn ev_config_validate_rejects_non_finite_temperature_fields() {
    let rejects = |mutate: &dyn Fn(&mut EvConfig)| {
        let mut cfg = minimal_ev_config();
        mutate(&mut cfg);
        cfg.validate()
    };

    // A non-finite pack or threshold temperature must fail loudly at the
    // config boundary: NaN falls through both comparison branches of
    // `linear_temp_derate` into the interpolation, so a NaN
    // `battery_temp_c` yields a NaN charge derate and silently poisons
    // charging power, SOC, and every downstream energy total.
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(
            rejects(&|c| c.battery_temp_c = Some(bad)).is_err(),
            "non-finite battery_temp_c ({bad}) must be rejected"
        );
        assert!(
            rejects(&|c| c.min_charge_temp_c = Some(bad)).is_err(),
            "non-finite min_charge_temp_c ({bad}) must be rejected"
        );
        assert!(
            rejects(&|c| c.full_power_temp_c = Some(bad)).is_err(),
            "non-finite full_power_temp_c ({bad}) must be rejected"
        );
        assert!(
            rejects(&|c| c.heater_threshold_c = Some(bad)).is_err(),
            "non-finite heater_threshold_c ({bad}) must be rejected"
        );
    }

    // An inverted derate ramp is a misconfiguration, not a model choice:
    // with min > full, `linear_temp_derate`'s `temp >= temp_max` branch
    // wins everywhere above temp_max, so a swapped pair silently charges
    // at full power across the band the user meant to derate.
    assert!(
        rejects(&|c| {
            c.min_charge_temp_c = Some(20.0);
            c.full_power_temp_c = Some(10.0);
        })
        .is_err(),
        "min_charge_temp_c > full_power_temp_c must be rejected"
    );

    // Boundary-legal: physically extreme but finite temperatures pass,
    // and an equal min/full pair is a legal (if abrupt) step cutoff.
    assert!(rejects(&|c| c.battery_temp_c = Some(-40.0)).is_ok());
    assert!(rejects(&|c| c.min_charge_temp_c = Some(-20.0)).is_ok());
    assert!(rejects(&|c| c.full_power_temp_c = Some(60.0)).is_ok());
    assert!(rejects(&|c| c.heater_threshold_c = Some(45.0)).is_ok());
    assert!(
        rejects(&|c| {
            c.min_charge_temp_c = Some(10.0);
            c.full_power_temp_c = Some(10.0);
        })
        .is_ok()
    );
}

#[test]
fn ev_config_validate_rejects_non_positive_and_non_finite_fuel_economy() {
    let mut valid = minimal_ev_config();
    valid.fuel_economy_j_per_m = Some(671.08);
    assert!(
        valid.validate().is_ok(),
        "a positive finite fuel_economy_j_per_m must be accepted"
    );

    let env = sample_env();
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut cfg = minimal_ev_config();
        cfg.fuel_economy_j_per_m = Some(bad);
        let err = cfg
            .validate()
            .expect_err(&format!("must reject fuel_economy_j_per_m={bad}"));
        assert!(
            err.to_string().contains("fuel_economy_j_per_m"),
            "error must name fuel_economy_j_per_m, got: {err}"
        );

        if bad.is_finite() {
            let ec =
                crate::EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg)
                    .unwrap();
            let mut ev = Ev::new(ec.clone());
            assert!(
                ev.init(&ec, &env).is_err(),
                "Ev::init must reject fuel_economy_j_per_m={bad}"
            );
        }
    }
}

#[test]
fn ev_init_typed_sets_fields_from_ev_config() {
    let cfg = EvConfig {
        capacity_j: 60.0 * 3.6e6,
        charging_level: Some("L2".to_string()),
        max_charging_power_w: 7200.0,
        charging_efficiency: Some(0.92),
        initial_soc: Some(0.5),
        ..minimal_ev_config()
    };
    let ec =
        crate::EquipmentConfig::from_typed("test_ev".to_string(), "EV".to_string(), cfg).unwrap();
    let mut ev = Ev::new(ec.clone());
    let env = sample_env();
    ev.init(&ec, &env).unwrap();
    assert_eq!(ev.battery_capacity_j_rated, 60.0 * 3.6e6);
    // The usable capacity at init: rated × SOH(1) × the temperature derate
    // at the ambient-resolved pack temperature (minimal_ev_config leaves
    // battery_temp_c unset → the 10 °C outdoor ambient).
    assert!((ev.battery_capacity_j - 60.0 * 3.6e6 * capacity_derate_at(10.0)).abs() < 1e-3);
    assert!((ev.charging_efficiency - 0.92).abs() < 1e-9);
    assert!((ev.soc - 0.5).abs() < 1e-9);
    assert_eq!(ev.charging_level, ChargingLevel::L2);
    assert!((ev.rated_power_w - 7200.0).abs() < 1e-6);
}

/// A `Manual` EV config carrying the given explicit schedule settings.
fn manual_ev_config(strategy: Option<&str>, policy: Option<&str>) -> EquipmentConfig {
    let mut raw = base_raw();
    raw.insert(
        KEY_DRIVER_MODE.to_string(),
        crate::config::ConfigValue::Text("Manual".to_string()),
    );
    if let Some(strategy) = strategy {
        raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(strategy.to_string()),
        );
    }
    if let Some(policy) = policy {
        raw.insert(
            KEY_PLUG_IN_POLICY.to_string(),
            crate::config::ConfigValue::Text(policy.to_string()),
        );
    }
    ev_config(raw)
}

/// A `Manual` EV registers no built-in driver, so an explicit
/// `charging_strategy` or `plug_in_policy` has no consumer. `init` emits
/// exactly one structured warning naming every unused setting, so the ignored
/// configuration is observable rather than silently inert; `Auto` consumes the
/// settings and does not warn.
#[test]
fn manual_mode_warns_about_explicit_schedule_settings() {
    let valid_strategy = r#"{"Immediate":{"target_soc":0.9}}"#;
    let valid_policy = r#""Always""#;

    // Manual with neither setting: no warning.
    let config = manual_ev_config(None, None);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();
    let mut drained = Vec::new();
    ev.drain_warnings(&mut drained);
    assert!(
        drained.is_empty(),
        "a Manual EV with no explicit schedule settings must not warn, got {drained:?}"
    );

    // Manual with each explicit setting (and both together): one warning
    // naming every unused field.
    for (strategy, policy, expected) in [
        (Some(valid_strategy), None, vec!["charging_strategy"]),
        (None, Some(valid_policy), vec!["plug_in_policy"]),
        (
            Some(valid_strategy),
            Some(valid_policy),
            vec!["charging_strategy", "plug_in_policy"],
        ),
    ] {
        let config = manual_ev_config(strategy, policy);
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).unwrap();
        let mut drained = Vec::new();
        ev.drain_warnings(&mut drained);
        assert_eq!(
            drained.len(),
            1,
            "exactly one warning for {expected:?}, got {drained:?}"
        );
        assert_eq!(drained[0].source.as_ref(), "EV #1");
        assert_eq!(drained[0].step_index, None);
        for field in expected {
            assert!(
                drained[0].message.contains(field),
                "the warning must name '{field}': {}",
                drained[0].message
            );
        }
        assert!(
            drained[0].message.contains("without a built-in driver"),
            "the warning must explain the setting is unused: {}",
            drained[0].message
        );
    }

    // The warning is Manual-only: Auto with explicit settings does not warn.
    let mut raw = base_raw();
    raw.insert(
        KEY_CHARGING_STRATEGY.to_string(),
        crate::config::ConfigValue::Text(valid_strategy.to_string()),
    );
    raw.insert(
        KEY_PLUG_IN_POLICY.to_string(),
        crate::config::ConfigValue::Text(valid_policy.to_string()),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();
    let mut drained = Vec::new();
    ev.drain_warnings(&mut drained);
    assert!(
        drained.is_empty(),
        "Auto mode consumes the explicit settings and must not warn, got {drained:?}"
    );
}

/// Parsing and validating `charging_strategy` and `plug_in_policy` is
/// unconditional: a malformed value fails `init` in `Manual` mode exactly as
/// it does in `Auto` mode, before any warning is raised.
#[test]
fn manual_mode_still_fails_closed_on_malformed_schedule_settings() {
    for (key, bad) in [
        (KEY_CHARGING_STRATEGY, "not json"),
        (KEY_CHARGING_STRATEGY, r#"{"NoSuchVariant":{}}"#),
        (KEY_PLUG_IN_POLICY, "not json"),
        (KEY_PLUG_IN_POLICY, r#"{"LowSoc":{"threshold":1.5}}"#),
    ] {
        let mut raw = base_raw();
        raw.insert(
            KEY_DRIVER_MODE.to_string(),
            crate::config::ConfigValue::Text("Manual".to_string()),
        );
        raw.insert(
            key.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        let err = ev
            .init(&config, &sample_env())
            .expect_err("malformed schedule settings must fail closed in Manual mode");
        assert!(
            err.to_string().contains(key),
            "the error must name {key}, got {err}"
        );
        let mut drained = Vec::new();
        ev.drain_warnings(&mut drained);
        assert!(
            drained.is_empty(),
            "a failed init must not also warn, got {drained:?}"
        );
    }
}
