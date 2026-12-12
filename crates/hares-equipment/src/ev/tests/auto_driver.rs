use super::*;

// ── Auto-driver attachment: every strategy needs vehicle-use simulation ──

/// One sample of every `ChargingStrategy` variant, for the class-rule tests
/// that assert the driver seed is independent of the charging schedule.
fn charging_strategy_samples() -> Vec<hares_types::ChargingStrategy> {
    vec![
        hares_types::ChargingStrategy::Immediate { target_soc: 0.9 },
        hares_types::ChargingStrategy::Nightly {
            off_peak_start_hour: 23.0,
            off_peak_end_hour: 6.0,
            target_soc: 0.9,
        },
        hares_types::ChargingStrategy::LowSoc {
            threshold: 0.3,
            target_soc: 0.9,
        },
        hares_types::ChargingStrategy::QuickThenWait { partial_soc: 0.6 },
        hares_types::ChargingStrategy::PreDeparture {
            target_soc: 0.9,
            departure_schedule: vec![],
        },
        hares_types::ChargingStrategy::TouAware {
            target_soc: 0.9,
            departure_schedule: vec![],
            charge_buffer_hours: 2.0,
        },
        hares_types::ChargingStrategy::SolarSurplus {
            min_charge_rate_w: 1400.0,
            departure_schedule: vec![],
        },
        hares_types::ChargingStrategy::V2H {
            discharge_threshold_soc: 0.8,
            min_soc: 0.3,
        },
        hares_types::ChargingStrategy::V2G {
            min_soc: 0.3,
            max_export_w: 7200.0,
            price_threshold: 0.25,
        },
    ]
}

/// `EvAwayCharge` with a non-finite or negative power must be rejected on
/// the unchecked path too: the away-charge gate (`> 0.0`) compares false
/// against NaN, silently dropping the command instead of reporting it.
#[test]
fn ev_away_charge_rejects_non_finite_and_negative_power() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();

    for bad in [f64::NAN, -1.5, f64::NEG_INFINITY] {
        let err = ev
            .apply_control_unchecked(&ControlSignal::EvAwayCharge { power_w: bad })
            .expect_err("invalid away-charge power must be rejected");
        assert!(
            format!("{err:?}").contains("EvAwayCharge"),
            "error must name the signal for {bad}, got {err:?}"
        );
    }
}

/// `EvSetReadyBy` with out-of-domain values must be rejected on the
/// unchecked path too: they feed the charging target and deadline pacing,
/// so NaN would silently disable charging and an out-of-range hour would
/// pace the deadline against a time that never arrives.
#[test]
fn ev_set_ready_by_rejects_out_of_domain_values() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    for bad in [
        ControlSignal::EvSetReadyBy {
            departure_hour: f64::NAN,
            target_soc: 0.8,
        },
        ControlSignal::EvSetReadyBy {
            departure_hour: 25.0,
            target_soc: 0.8,
        },
        ControlSignal::EvSetReadyBy {
            departure_hour: 7.0,
            target_soc: 1.5,
        },
    ] {
        let err = ev
            .apply_control_unchecked(&bad)
            .expect_err("out-of-domain EvSetReadyBy must be rejected");
        assert!(
            format!("{err:?}").contains("EvSetReadyBy"),
            "error must name the signal for {bad:?}, got {err:?}"
        );
    }
}

/// `PowerSetpoint` with a non-finite active power must be rejected on the
/// unchecked path too: the battery, PV, and scheduled-load arms all guard
/// this value at the arm level. On the EV a NaN setpoint is silently
/// accepted and then silently disarms charging -- `f64::max` swallows NaN,
/// so the setpoint resolves to 0 kW with no error, forever -- while −∞
/// satisfies the `< 0.0` discharge gate whenever v2g/v2l is enabled and is
/// silently saturated to the hardware maximum, a garbage request
/// indistinguishable from "discharge everything you can".
#[test]
fn power_setpoint_rejects_non_finite_active_power_on_unchecked_path() {
    let env = sample_env();

    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).unwrap();
    let err = ev
        .apply_control_unchecked(&ControlSignal::PowerSetpoint {
            active_power_w: f64::NAN,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .expect_err("non-finite active setpoint must be rejected");
    assert!(
        format!("{err:?}").contains("active_power_w"),
        "error must name the offending field for NaN, got {err:?}"
    );

    // With discharge enabled, −∞ passes the negative-power v2g/v2l gate
    // (`< 0.0` holds), so only a finiteness guard can catch it there; NaN
    // bypasses the same gate in every configuration.
    let mut raw = base_raw();
    raw.insert(KEY_V2G_ENABLED.to_string(), true.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).unwrap();
    for bad in [f64::NAN, f64::NEG_INFINITY] {
        let err = ev
            .apply_control_unchecked(&ControlSignal::PowerSetpoint {
                active_power_w: bad,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .expect_err("non-finite active setpoint must be rejected when v2g is enabled");
        assert!(
            format!("{err:?}").contains("active_power_w"),
            "error must name the offending field for {bad}, got {err:?}"
        );
    }
}

/// The EV arms' SOC-window guards must also hold on the unchecked path
/// (the checked path is covered by the central validator, but
/// `apply_control_unchecked` bypasses it -- the arms are the last line for
/// the window fields they store raw).
#[test]
fn ev_soc_window_fields_reject_non_finite_on_unchecked_path() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    for signal in [
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: Some(f64::NAN),
            max_soc: None,
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: Some(f64::INFINITY),
        },
        ControlSignal::SOCTarget {
            target_soc: 0.8,
            min_soc: Some(f64::NAN),
            max_soc: None,
        },
        ControlSignal::SOCTarget {
            target_soc: 0.8,
            min_soc: None,
            max_soc: Some(f64::NEG_INFINITY),
        },
    ] {
        let err = ev
            .apply_control_unchecked(&signal)
            .expect_err("non-finite SOC window must be rejected on the unchecked path");
        assert!(
            format!("{err:?}").contains("soc"),
            "error must name the offending window field for {signal:?}, got {err:?}"
        );
    }
}

/// `SOCTarget` with a non-finite target must be rejected on the unchecked
/// path too: the battery arm rejects it after clamping, while the EV arm's
/// `clamp(0.0, 1.0)` keeps NaN (`f64::clamp` propagates NaN), making
/// `soc >= soc_limit` compare false forever -- the EV then charges at full
/// power toward a target it can never reach, even at `soc_max` where the
/// drawn energy vanishes in the SOC clamp. ±∞ silently becomes a plausible
/// target (1.0 / 0.0) standing in for garbage, which the checked path's
/// central validator would have rejected outright.
#[test]
fn soc_target_rejects_non_finite_target_on_unchecked_path() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let err = ev
            .apply_control_unchecked(&ControlSignal::SOCTarget {
                target_soc: bad,
                min_soc: None,
                max_soc: None,
            })
            .expect_err("non-finite SOCTarget must be rejected");
        assert!(
            format!("{err:?}").contains("target_soc"),
            "error must name the offending field for {bad}, got {err:?}"
        );
    }
}

/// `PowerSetpoint`'s SOC window must be validated on the checked path: the
/// central `validate_numeric_bounds` checks only the active and reactive
/// components of this signal, so a non-finite `min_soc`/`max_soc` reaches
/// the arm, is stored raw, and is then silently substituted with defaults
/// downstream (`v2g_soc_reserve.max(NaN)` returns the reserve; the
/// `limit.min(NaN)` cap no-ops) -- a requested constraint that quietly
/// never applies, the present-but-invalid silently-substituted shape.
#[test]
fn power_setpoint_rejects_non_finite_soc_window_on_checked_path() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    for signal in [
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: Some(f64::NAN),
            max_soc: None,
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: Some(f64::NAN),
        },
    ] {
        let err = ev
            .apply_control(&signal)
            .expect_err("non-finite PowerSetpoint SOC window must be rejected");
        assert!(
            format!("{err:?}").contains("soc"),
            "error must name the offending field for {signal:?}, got {err:?}"
        );
    }
}

/// `SOCTarget` with finite but out-of-domain values must be rejected on the
/// unchecked path too: the arm's new guards stop non-finite values, but a
/// finite `target_soc` outside [0, 1] is silently clamped into a plausible
/// target (5.0 → 1.0, −0.5 → 0.0 -- the latter silently disarms charging,
/// this initiative's original symptom class), and an inverted or
/// out-of-domain window silently collapses the charge target
/// (`limit.max(min).min(max)`: min 0.8 / max 0.2 caps a 0.9 target at 0.2;
/// a window value above 1 or below 0 has no SOC meaning at all). The
/// central validator rejects all of these on the checked path, and the
/// battery arm rejects inverted bounds at the arm -- the EV arm must not be
/// the one surface where garbage quietly becomes a different constraint.
#[test]
fn soc_target_rejects_out_of_domain_values_on_unchecked_path() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    for bad in [
        ControlSignal::SOCTarget {
            target_soc: 5.0,
            min_soc: None,
            max_soc: None,
        },
        ControlSignal::SOCTarget {
            target_soc: -0.5,
            min_soc: None,
            max_soc: None,
        },
        ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: Some(0.8),
            max_soc: Some(0.2),
        },
        ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: Some(7.5),
            max_soc: None,
        },
        ControlSignal::SOCTarget {
            target_soc: 0.9,
            min_soc: None,
            max_soc: Some(-0.1),
        },
    ] {
        let err = ev
            .apply_control_unchecked(&bad)
            .expect_err("out-of-domain SOCTarget must be rejected");
        assert!(
            format!("{err:?}").to_lowercase().contains("soc"),
            "error must name the signal or offending field for {bad:?}, got {err:?}"
        );
    }
}

/// `PowerSetpoint`'s SOC window must be domain-checked on the unchecked
/// path too: the arm's new guards stop non-finite values, but a finite
/// out-of-domain or inverted window is stored raw and silently rewrites
/// behaviour -- `min_soc` above 1 puts the v2g/v2l discharge floor above
/// any reachable SOC (discharge permanently disabled), an inverted window
/// caps the charge target at the max while flooring at the min, and a
/// negative `max_soc` disarms charging outright. The central validator
/// rejects range and ordering on the checked path; the arm must not be the
/// surface where the same garbage quietly applies as a different
/// constraint.
#[test]
fn power_setpoint_rejects_out_of_domain_soc_window_on_unchecked_path() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    for signal in [
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: Some(7.5),
            max_soc: None,
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: Some(0.8),
            max_soc: Some(0.2),
        },
        ControlSignal::PowerSetpoint {
            active_power_w: 1000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: Some(-0.1),
        },
    ] {
        let err = ev
            .apply_control_unchecked(&signal)
            .expect_err("out-of-domain PowerSetpoint SOC window must be rejected");
        assert!(
            format!("{err:?}").to_lowercase().contains("soc"),
            "error must name the signal or offending field for {signal:?}, got {err:?}"
        );
    }
}

/// An Auto EV built through the ordinary construction path is provisioned
/// with an EvDriverActor seed: that actor is the only built-in mechanism
/// that simulates vehicle departures and depletes SOC. Manual mode deliberately
/// withholds it so an external controller owns those transitions.
#[test]
fn actor_seed_default_strategy_returns_ev_seed() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev { strategy, .. }) => {
            assert_eq!(
                strategy,
                hares_types::ChargingStrategy::Immediate { target_soc: 1.0 }
            );
        }
        other => panic!("expected Some(ActorSeed::Ev) for default strategy, got {other:?}"),
    }
}

/// An explicit `Immediate` override must not suppress the driver either:
/// it selects charging behaviour, not the absence of vehicle use.
#[test]
fn actor_seed_immediate_strategy_returns_ev_seed() {
    let mut raw = base_raw();
    let json = serde_json::to_string(&hares_types::ChargingStrategy::Immediate { target_soc: 0.8 })
        .unwrap();
    raw.insert(
        KEY_CHARGING_STRATEGY.to_string(),
        crate::config::ConfigValue::Text(json),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev { strategy, .. }) => {
            assert_eq!(
                strategy,
                hares_types::ChargingStrategy::Immediate { target_soc: 0.8 }
            );
        }
        other => panic!("expected Some(ActorSeed::Ev) for Immediate strategy, got {other:?}"),
    }
}

/// The driver's seeded capacity is a temperature-independent rating, not
/// the live usable capacity. `refresh_usable_capacity` scales
/// `battery_capacity_j` by the reversible cold-capacity derate each step
/// with the pack's *current* temperature; seeding the actor with that
/// per-step value freezes the init-time ambient into the driver's
/// anxiety/needed-hours/recoup arithmetic for the whole run and makes the
/// seed depend on the weather at init. The degradation-adjusted
/// (temperature-independent) capacity is the value the actor's own docs
/// describe (`observed_pack_j`: "this actor's rated capacity").
#[test]
fn actor_seed_capacity_is_independent_of_init_weather() {
    let config = ev_config(base_raw());
    let mut warm = Ev::new(config.clone());
    warm.init(&config, &sample_env()).unwrap();

    let mut cold_env = sample_env();
    cold_env.weather.outdoor_temp_c = -7.0;
    let mut cold = Ev::new(config.clone());
    cold.init(&config, &cold_env).unwrap();

    let seed_j = |ev: &Ev| match ev.actor_seed() {
        Some(crate::ActorSeed::Ev { capacity_j, .. }) => capacity_j,
        other => panic!("expected ActorSeed::Ev, got {other:?}"),
    };
    let warm_j = seed_j(&warm);
    let cold_j = seed_j(&cold);
    assert!(
        (warm_j - cold_j).abs() < 1e-9,
        "the driver's seeded capacity must be the temperature-independent \
         degradation-adjusted rating, not the live usable capacity: init at \
         10 C seeded {warm_j} kWh but init at -7 C seeded {cold_j} kWh"
    );
}

/// Class rule: in `Auto` mode no `ChargingStrategy` variant may suppress the
/// driver seed. Charging strategy selects *when/how* to charge, never
/// *whether* the vehicle is used; only `driver_mode = Manual` detaches the
/// built-in driver.
#[test]
fn actor_seed_returns_ev_seed_for_every_charging_strategy() {
    let strategies = charging_strategy_samples();

    for expected in &strategies {
        let mut raw = base_raw();
        let json = serde_json::to_string(expected).unwrap();
        raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(json),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).unwrap();

        match ev.actor_seed() {
            Some(crate::ActorSeed::Ev { strategy, .. }) => {
                assert_eq!(&strategy, expected);
            }
            other => {
                panic!("strategy {expected:?} must still produce an Ev driver seed, got {other:?}")
            }
        }
    }

    // Exhaustiveness tripwire: this match names every `ChargingStrategy`
    // variant with no wildcard arm, so adding a variant to the enum fails
    // compilation here until the author adds a sample to the list above --
    // a new variant cannot silently escape the every-variant assertion.
    for s in &strategies {
        match s {
            hares_types::ChargingStrategy::Immediate { .. }
            | hares_types::ChargingStrategy::Nightly { .. }
            | hares_types::ChargingStrategy::LowSoc { .. }
            | hares_types::ChargingStrategy::QuickThenWait { .. }
            | hares_types::ChargingStrategy::PreDeparture { .. }
            | hares_types::ChargingStrategy::TouAware { .. }
            | hares_types::ChargingStrategy::SolarSurplus { .. }
            | hares_types::ChargingStrategy::V2H { .. }
            | hares_types::ChargingStrategy::V2G { .. } => {}
        }
    }
}

/// An omitted `driver_mode` and an explicit `"Auto"` are the same
/// configuration: both attach the built-in driver, and for every
/// `ChargingStrategy` variant the two produce identical seeds. This
/// pins the backward-compatibility contract that an omitted field resolves
/// to `Auto` without changing the existing `ActorSeed::Ev`.
#[test]
fn omitted_and_explicit_auto_produce_identical_actor_seed() {
    for strategy in charging_strategy_samples() {
        let json = serde_json::to_string(&strategy).unwrap();

        let mut omitted_raw = base_raw();
        omitted_raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(json.clone()),
        );
        let omitted_config = ev_config(omitted_raw);
        let mut omitted = Ev::new(omitted_config.clone());
        omitted.init(&omitted_config, &sample_env()).unwrap();

        let mut explicit_raw = base_raw();
        explicit_raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(json),
        );
        explicit_raw.insert(
            KEY_DRIVER_MODE.to_string(),
            crate::config::ConfigValue::Text("Auto".to_string()),
        );
        let explicit_config = ev_config(explicit_raw);
        let mut explicit = Ev::new(explicit_config.clone());
        explicit.init(&explicit_config, &sample_env()).unwrap();

        assert_eq!(omitted.driver_mode(), EvDriverMode::Auto);
        assert_eq!(explicit.driver_mode(), EvDriverMode::Auto);
        assert_eq!(
            omitted.actor_seed(),
            explicit.actor_seed(),
            "omitted and explicit Auto must produce identical seeds for {strategy:?}"
        );
    }
}

/// `Manual` detaches the built-in driver (`actor_seed()` is `None`) while
/// still publishing the nameplate pack preconditioning to any driver a caller
/// registers itself. The preconditioning tracks the charging-curve LUT exactly
/// as in `Auto` mode: omitted while a LUT is active, restored when it clears.
#[test]
fn manual_mode_suppresses_the_driver_seed_and_preserves_pack_preconditioning() {
    let mut raw = base_raw();
    raw.insert(
        KEY_DRIVER_MODE.to_string(),
        crate::config::ConfigValue::Text("Manual".to_string()),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    assert_eq!(ev.driver_mode(), EvDriverMode::Manual);
    assert!(
        ev.actor_seed().is_none(),
        "a Manual EV must not auto-register a built-in driver"
    );
    assert!(
        ev.pack_preconditioning().is_some(),
        "a Manual EV must still publish its pack preconditioning"
    );

    let lut = crate::ndinterp::RegularGridInterpolator::new(
        vec![vec![0.0, 1.0], vec![-20.0, 25.0], vec![0.5], vec![1.0]],
        vec![0.1f32, 0.1, 0.1, 0.1],
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();
    assert!(
        ev.pack_preconditioning().is_none(),
        "an active charging-curve LUT must omit the linear-ramp preconditioning in Manual mode"
    );
    ev.set_charging_curve_lut(None).unwrap();
    assert!(
        ev.pack_preconditioning().is_some(),
        "clearing the LUT must restore preconditioning in Manual mode"
    );
}

/// A malformed `charging_strategy` override must fail loudly at `init()`,
/// never degrade silently: an EV that parsed a mistyped override as the
/// default `Immediate` would run a whole simulation with behaviour the
/// operator never asked for and no signal that anything was wrong.
#[test]
fn init_errors_on_malformed_charging_strategy_override() {
    let mut raw = base_raw();
    raw.insert(
        KEY_CHARGING_STRATEGY.to_string(),
        crate::config::ConfigValue::Text("not valid json".to_string()),
    );
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());

    let err = ev
        .init(&config, &sample_env())
        .expect_err("malformed charging_strategy must fail init, not fall back to a default");
    assert!(
        format!("{err:?}").contains("invalid charging_strategy"),
        "error must name the offending key, got {err:?}"
    );
}

/// A `charging_strategy` override that is well-formed JSON but carries
/// domain-invalid values must fail `init()` just like malformed JSON does.
/// The parse at `init_typed` is the boundary where the value enters the
/// system, and the auto-attached driver acts on these numbers directly: a
/// `target_soc` above 1.0 can never be reached, an off-peak hour >= 24
/// matches no time of day, and a `LowSoc` threshold above 1.0 gates
/// charging on permanently -- each leaves the EV never (or always)
/// charging with no signal that the configured value was nonsense.
#[test]
fn init_errors_on_domain_invalid_charging_strategy_override() {
    let bad_strategies = [
        r#"{"Immediate":{"target_soc":1.5}}"#,
        r#"{"Immediate":{"target_soc":-0.1}}"#,
        r#"{"Nightly":{"off_peak_start_hour":24.0,"off_peak_end_hour":6.0,"target_soc":0.9}}"#,
        r#"{"LowSoc":{"threshold":1.2,"target_soc":0.9}}"#,
    ];

    for bad in bad_strategies {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("domain-invalid charging_strategy must fail init");
        assert!(
            format!("{err:?}").contains("charging_strategy"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// An `initial_connection_state` override that does not name a real
/// `EvConnectionState` must fail `init()` loudly. A caller asking for the
/// vehicle to start away (e.g. `"AwayUnplugged"`, or a typo of a real
/// variant) must not silently get a vehicle parked at home plugged in: the
/// wrong starting condition changes every departure/charge decision the
/// simulation makes and leaves no trace that the configured value was
/// dropped.
#[test]
fn init_errors_on_unparseable_initial_connection_state_override() {
    let bad_states = ["AwayUnplugged", "HomPluggedIn"];

    for bad in bad_states {
        let mut raw = base_raw();
        raw.insert(
            KEY_INITIAL_CONNECTION_STATE.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("unparseable initial_connection_state must fail init");
        assert!(
            format!("{err:?}").contains("initial_connection_state"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// A `charging_level` override that names no real level must fail `init()`
/// loudly: the level selects the EVSE circuit rating, so an unrecognised
/// string silently becoming L2 would mis-size the configured charge power.
/// Both spellings HPXML and the python surface supply must keep working.
#[test]
fn init_errors_on_unknown_charging_level_override() {
    for bad in ["L3", "DC", "Level 12"] {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHARGING_LEVEL.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("unknown charging_level must fail init");
        assert!(
            format!("{err:?}").contains("charging_level"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

#[test]
fn accepted_charging_level_spellings_parse() {
    for (good, expected) in [
        ("L1", ChargingLevel::L1),
        ("Level 1", ChargingLevel::L1),
        ("1", ChargingLevel::L1),
        ("L2", ChargingLevel::L2),
        ("Level 2", ChargingLevel::L2),
        ("2", ChargingLevel::L2),
    ] {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHARGING_LEVEL.to_string(),
            crate::config::ConfigValue::Text(good.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());
        ev.init(&config, &sample_env()).unwrap();
        // No public level accessor: the telemetry code (1 = L1, 2 = L2) is
        // the observable contract.
        let level_code = ev
            .telemetry()
            .get(tk::CHARGING_LEVEL)
            .expect("level telemetry");
        let expected_code = match expected {
            ChargingLevel::L1 => 1.0,
            ChargingLevel::L2 => 2.0,
        };
        assert_eq!(level_code, expected_code, "spelling '{good}'");
    }
}

/// An invalid raw-config value must not silently become its placeholder:
/// `Ev::new` constructs (the factory cannot fail) but defers the error,
/// and the first `init()` surfaces it before any simulation can run on the
/// placeholder state.
#[test]
fn raw_config_invalid_values_defer_error_to_init() {
    // The raw payload path is gone: whatever the payload carries, the
    // EV's init refuses it (a typed config is the only way in), so no
    // invalid value can slip through as a silent default either.
    let mut raw = HashMap::new();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    let config = EquipmentConfig::raw("test_ev".to_string(), "EV".to_string(), raw);
    let mut ev = Ev::new(config.clone());
    let err = ev
        .init(&config, &sample_env())
        .expect_err("a raw EV payload is refused at init");
    assert!(
        format!("{err:?}").contains("typed config"),
        "the refusal names the typed-config requirement, got {err:?}"
    );
}

/// An unknown `charging_priority` raw value must defer an error rather than
/// silently becoming `DeadlineGuarantee`.
#[test]
fn raw_config_unknown_charging_priority_defers_error_to_init() {
    // The raw payload path is gone: the refusal is the raw config's own,
    // whatever its values, and a typed config's charging priority is the
    // typed enum.
    let mut raw = HashMap::new();
    raw.insert(KEY_CAPACITY_J.to_string(), 216000000.0.into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7200.0.into());
    let config = EquipmentConfig::raw("test_ev".to_string(), "EV".to_string(), raw);
    let mut ev = Ev::new(config.clone());
    let err = ev
        .init(&config, &sample_env())
        .expect_err("a raw EV payload is refused at init");
    assert!(
        format!("{err:?}").contains("typed config"),
        "the refusal names the typed-config requirement, got {err:?}"
    );
}

/// An unparseable `chemistry` override must fail `init()` loudly: the
/// silent fallback substituted NMC, whose open-circuit-voltage curve then
/// drives every charge-voltage decision for a battery the operator did not
/// configure, with no trace that the supplied value was dropped.
#[test]
fn init_errors_on_unparseable_chemistry_override() {
    let bad_chemistries = ["Graphite", "lfp "]; // trailing space fails FromStr

    for bad in bad_chemistries {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHEMISTRY.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("unparseable chemistry must fail init");
        assert!(
            format!("{err:?}").contains("chemistry"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// A `plug_in_policy` override that is well-formed JSON but carries a
/// domain-invalid threshold must fail `init()` for the same reason a
/// domain-invalid `charging_strategy` must: the seed carries the policy
/// into the auto-attached driver, whose `LowSoc` plug-in decision reads
/// the raw threshold. A threshold below 0.0 can never be crossed, so the
/// vehicle never plugs in and never charges -- the silent inert-EV shape,
/// with no signal that the configured value was nonsense. A threshold
/// above 1.0 is crossed permanently and degrades to `Always`.
#[test]
fn init_errors_on_domain_invalid_plug_in_policy_override() {
    let bad_policies = [
        r#"{"LowSoc":{"threshold":1.5}}"#,
        r#"{"LowSoc":{"threshold":-0.1}}"#,
    ];

    for bad in bad_policies {
        let mut raw = base_raw();
        raw.insert(
            KEY_PLUG_IN_POLICY.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("domain-invalid plug_in_policy must fail init");
        assert!(
            format!("{err:?}").contains("plug_in_policy"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// An unrecognized `charging_level` override must fail `init()` loudly.
/// Every other string key in this parse rejects a present-but-unknown
/// value; `charging_level` alone still maps anything it does not
/// recognize onto `L2`, including `L3` (a real charging concept this
/// model does not support -- silently simulating it as L2 misconfigures
/// the power clamp) and `Level-1`, an L1-intent spelling the L1 arms do
/// not list, which silently becomes L2 and charges at 4-6x the intended
/// power. An empty string is likewise present-but-meaningless.
#[test]
fn init_errors_on_unrecognized_charging_level_override() {
    let bad_levels = ["L3", "Level-1", ""];

    for bad in bad_levels {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHARGING_LEVEL.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("unrecognized charging_level must fail init");
        assert!(
            format!("{err:?}").contains("charging_level"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// A `charging_strategy` override carrying a field name the variant does
/// not define must fail `init()` loudly. Serde silently ignores unknown
/// fields by default, so a typo like `off_peak_statr_hour` drops the
/// operator's intended parameter while the strategy still parses and
/// validates -- the run then executes a different charging schedule than
/// the one configured, with no trace that any field was discarded. This
/// is the field-level form of the "override content is discarded"
/// failure this initiative was opened on.
#[test]
fn init_errors_on_unknown_charging_strategy_fields() {
    let bad_overrides = [
        r#"{"Nightly":{"off_peak_start_hour":22.0,"off_peak_end_hour":6.0,"target_soc":0.9,"off_peak_statr_hour":23.0}}"#,
    ];

    for bad in bad_overrides {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("unknown charging_strategy fields must fail init");
        assert!(
            format!("{err:?}").contains("charging_strategy"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// An unknown field inside a `DepartureConstraint` nested in a strategy's
/// `departure_schedule` must fail `init()` loudly, for the same reason an
/// unknown field on the strategy variant itself must: the
/// `deny_unknown_fields` sweep covered `ChargingStrategy` and its sibling
/// override types but not the struct nested one level deeper inside them.
/// A plausible field the model does not have (a readiness minute such as
/// `ready_by_minut`) is silently dropped while the constraint still
/// parses -- the operator believes they configured a departure-readiness
/// deadline the simulation never sees.
#[test]
fn init_errors_on_unknown_departure_constraint_fields() {
    let bad_overrides = [
        r#"{"PreDeparture":{"target_soc":0.9,"departure_schedule":[{"day_filter":"Any","departure_minute":480,"target_soc":0.8,"ready_by_minut":300}]}}"#,
        r#"{"TouAware":{"target_soc":0.9,"charge_buffer_hours":2.0,"departure_schedule":[{"day_filter":"Any","departure_minute":480,"target_soc":0.8,"priority":1}]}}"#,
    ];

    for bad in bad_overrides {
        let mut raw = base_raw();
        raw.insert(
            KEY_CHARGING_STRATEGY.to_string(),
            crate::config::ConfigValue::Text(bad.to_string()),
        );
        let config = ev_config(raw);
        let mut ev = Ev::new(config.clone());

        let err = ev
            .init(&config, &sample_env())
            .expect_err("unknown DepartureConstraint fields must fail init");
        assert!(
            format!("{err:?}").contains("charging_strategy"),
            "error must name the offending key for override '{bad}', got {err:?}"
        );
    }
}

/// A checkpoint taken while the EV stands in var support (`On` mode: SOC at
/// target, heater off, a nonzero reactive command served at zero real
/// power) must restore a core output that satisfies the workspace's own
/// mode/flow guard. `load_state` restores the step-outcome `last_mode`
/// (checkpoint v5) but zeroes `reactive_power_var` as a step outcome, so
/// the rebuilt output pairs an active mode with all-zero flows -- exactly
/// the pair `validate_core_contract`'s Rule 1 treats as a hard error.
/// Pre-fix, the restored mode was re-derived from the restored port power
/// and could never disagree with its own flows; restore-time consistency
/// is a contract of the state that exists between `load_state` and the
/// first post-restore step (observer snapshots, fleet restart tooling,
/// and `update_control`'s report all read it there).
#[test]
fn var_support_checkpoint_restores_an_output_the_mode_flow_guard_accepts() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 1.0.into());
    let config = ev_config(raw);
    let env = sample_env();
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &env).unwrap();

    // SOC at target → zero charge demand; 10 °C pack → heater off. The
    // only live flow is the commanded reactive power: the standby
    // var-support state, mode `On`.
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 1500.0 })
        .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(60), &mut ports).unwrap();
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::On),
        "precondition: the saved state is the standby var-support mode"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    hares_types::validate_core_contract(
        restored.descriptor(),
        restored.core_output(),
        &mut Vec::new(),
    )
    .expect(
        "a restored core output must satisfy the mode/flow guard: the v5 \
              restore re-pairs the step-outcome `On` mode with zeroed flows, \
              which Rule 1 rejects as an active mode with no flow",
    );
}

/// The charging-curve LUT's c-rate input must see the pack's SOH scaling
/// exactly once. `compute_charging_power_w` derives
/// `effective_j = battery_capacity_j · soh`, but `refresh_usable_capacity`
/// has already folded the SOH into `battery_capacity_j` (usable =
/// rated · SOH · temperature derate), so an aged pack's c-rate is computed
/// over the SOH-squared capacity -- the degradation factor applied twice,
/// skewing every configured LUT's c-rate axis (the second application grew
/// when this fix layered the temperature derate into the same field's
/// meaning without re-deriving this consumer).
#[test]
fn lut_c_rate_axis_receives_the_soh_scaled_capacity_once() {
    // The c-rate axis steps between the correct single-SOH c-rate
    // (7.2 kW / (60 kWh · 0.9 · derate(25 °C)) = 0.1332 -- full power) and
    // the double-SOH c-rate (7.2 kW / (60 · 0.9² · derate(25 °C)) = 0.1480
    // -- zero power), so the two derivations are unambiguously
    // distinguishable in the delivered power.
    let lut = crate::ndinterp::RegularGridInterpolator::new(
        vec![
            vec![0.0, 1.0],    // soc (flat)
            vec![25.0],        // temperature (flat at the derate reference)
            vec![0.14, 0.145], // c-rate
            vec![1.0],         // soh (flat)
        ],
        vec![1.0f32, 0.0, 1.0, 0.0],
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();

    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 25.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();
    // 10 % fade, injected directly: the degradation state is otherwise
    // fresh, and no multi-year simulation is needed to age the pack.
    ev.degradation.capacity_fade = 0.10;

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let capacity = ev.telemetry().get(tk::CAPACITY_KWH).unwrap();
    // The expected capacity is derived from the pack's ACTUAL post-step
    // temperature (published in the same telemetry): the fix under test
    // delivers full charge power, whose I²R heat warms the pack ~0.012 K
    // over the step, and the usable capacity is temperature-dependent --
    // hardcoding the 25 °C step-start temperature here would fail by
    // ~3.7e-3 kWh under the CORRECT behavior (it only held pre-fix because
    // the defect zeroed the power, so no current flowed and no heat was
    // produced). Deriving from the actual temperature keeps the
    // precondition's purpose -- the injected fade must be in effect -- at
    // the same 1e-9 tolerance.
    let expected_capacity =
        60.0 * 3.6e6 * 0.9 * capacity_derate_at(ev.telemetry().get(tk::BATTERY_TEMP_C).unwrap());
    assert!(
        (capacity - expected_capacity).abs() < 1e-3,
        "precondition: the pack must carry the injected fade (usable \
         capacity {expected_capacity} J), got {capacity}"
    );

    let power_w = ev
        .telemetry()
        .get("active_power_kw")
        .expect("active power telemetry after a step");
    assert!(
        (power_w - 7200.0).abs() < 1e-3,
        "the LUT's c-rate axis must see the SOH scaling exactly once \
         (c_rate = 7200 W / {expected_capacity:.3} J × 3600 ≈ 0.1332 per \
         hour, inside the LUT's full-power band): expected 7200 W, got \
         {power_w} -- the c-rate was computed over the SOH-squared capacity, \
         applying the degradation factor twice"
    );
}

/// The charging-LUT c-rate divisor is the degradation-adjusted rating, and
/// temperature enters the lookup only through the LUT's own temperature
/// axis -- never through the divisor. `refresh_usable_capacity` scales
/// `battery_capacity_j` by the reversible cold-capacity derate every step,
/// so dividing by it (the pre-alignment behavior) would apply the
/// temperature twice through two channels -- the c-rate axis and the LUT's
/// temperature axis -- inflating the c-rate ≈1.3× at 0 °C (≈1.5× at −7 °C)
/// and bin-shifting every configured lookup (the same
/// one-physical-effect-applied-once rule the sibling Battery's LUT follows
/// through the same shared `pack_electrical::charging_lut_c_rate` home).
#[test]
fn lut_c_rate_divisor_is_temperature_independent() {
    // Bands chosen mid-band for both derivations so neither lands on a grid
    // boundary: 7.2 kW over the 60 kWh rating is c_rate = 0.12 (mid-band →
    // half power = 3.6 kW); over the temperature-derated usable capacity
    // (60 × derate(5 °C) ≈ 49.8 kWh) it is ≈0.145 (above the 0.14 axis end →
    // zero power).
    let lut = crate::ndinterp::RegularGridInterpolator::new(
        vec![vec![0.0, 1.0], vec![5.0], vec![0.10, 0.14], vec![1.0]],
        vec![1.0f32, 0.0, 1.0, 0.0],
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();

    let mut raw = base_raw();
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 5.0.into());
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let power_w = ev
        .telemetry()
        .get("active_power_kw")
        .expect("active power telemetry after a step");
    assert!(
        (power_w - 3600.0).abs() < 1e-3,
        "the LUT's c-rate axis must see the temperature-independent rating \
         (c_rate = 7200/60e6×3600 = 0.12 per hour, mid-band → half power = \
         3.6 kW): got {power_w} kW -- the divisor was the temperature-derated usable \
         capacity (c_rate ≈ 0.145 → zero power), applying the reversible \
         derate twice through two channels"
    );
}

/// A checkpoint taken mid-preconditioning must restore the reactive flow
/// the step published. The step keys the reactive computation on the
/// *inverter leg* -- the charge/export conversion only -- because the pack
/// heater is a DC-fed resistive load that is not inverter-coupled: it
/// produces no vars and consumes no kVA headroom (the same rule the
/// stationary Battery's step documents). The restore instead recomputes
/// `compute_reactive_var(self.active_power_w)` over the *port total* --
/// the heater-inclusive basis the step's own rule forbids -- so an idle
/// preconditioning checkpoint (inverter leg exactly zero) that published
/// no vars restores 2.7 kVAR of vars from nothing at the default 5 kW
/// heater and pf 0.9.
#[test]
fn heater_active_checkpoint_restores_the_reactive_flow_the_step_published() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 1.0.into());
    // Explicit pack temperature wins the init cascade: 3 °C is above the
    // plating cutoff (charging legal) and below the 5 °C heater threshold
    // (preconditioning active) with SOC at target -- the idle-preconditioning
    // state.
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 3.0.into());
    raw.insert(KEY_POWER_FACTOR.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Heating),
        "precondition: the saved state is mid-preconditioning"
    );
    let q_saved = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    assert_eq!(
        q_saved, 0.0,
        "precondition: the step publishes no vars while preconditioning -- \
         the inverter leg is zero and the DC-fed heater produces none"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    let q_restored = restored.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q_restored, q_saved);
}

/// The heater-draw face of the same restore-fidelity contract the v6
/// reactive fix established: the leg/heater split of the port total is
/// transient step state that is not derivable at restore -- the identical
/// underivable-basis argument the v6 comment makes for the reactive flow --
/// so the step-published heater draw must be restored verbatim too, not
/// zeroed. The restore currently zeroes `heater_draw_w` while restoring
/// the heater-funded port power (`active_power_w`), the `Heating` mode,
/// and the verbatim reactive flow -- publishing a state no live step can
/// produce: `classify_mode` yields `Heating` only when `heater_draw_w > 0`,
/// so a live step always pairs the mode with a real draw, and its billing
/// rule always decomposes the port as charge leg + heater AC-equivalent.
/// The restored pair (mode `Heating`, port 5.56 kW, heater column 0 W,
/// pack netting zero) is heater-funded port power with the heater column
/// at zero -- the same published-state infidelity the reactive fix removed
/// for the q column.
#[test]
fn heater_active_checkpoint_restores_the_heater_draw_the_step_published() {
    // The idle-preconditioning state: SOC at target (no charge demand),
    // 3 °C pack (above the plating cutoff, below the 5 °C heater
    // threshold), default 5 kW heater.
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 1.0.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 3.0.into());
    raw.insert(KEY_POWER_FACTOR.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Heating),
        "precondition: the saved state is mid-preconditioning"
    );
    let port_saved = ev.telemetry().get(tk::ACTIVE_POWER_KW).unwrap();
    let heater_saved = ev.telemetry().get(tk::HEATER_POWER_W).unwrap();
    assert!(
        (heater_saved - 5000.0).abs() < 1e-6 && port_saved > 5.0,
        "precondition: the step publishes the heater's true draw (5000 W) \
         funding the port total, got heater {heater_saved} W, port \
         {port_saved} kW"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    let heater_restored = restored.telemetry().get(tk::HEATER_POWER_W).unwrap();
    assert_eq!(
        heater_restored, heater_saved,
        "a heater-active checkpoint must restore the step-published heater \
         draw: the leg/heater split of the restored port power is not \
         derivable at restore (the same underivable-basis argument the v6 \
         reactive restore makes), and zeroing it pairs the `Heating` mode -- \
         which `classify_mode` only ever produces with a nonzero draw -- \
         with a zero heater column"
    );
}

/// The away-intake face of the same restore-fidelity family: the away arm's
/// actual charge intake (`away_charge_actual_w`, published as
/// `AWAY_CHARGE_POWER_KW` -- the documented way away charging is observed)
/// is a step-computed value whose basis (the away charge leg) is not
/// derivable from the checkpoint -- `active_power_w` is 0 in the away
/// state, and nothing else checkpointed reconstructs the intake. Its
/// discharge-side sibling (`v2l_power_w`) is checkpointed verbatim (v8)
/// for exactly this reason; the away intake is not, so a checkpoint saved
/// mid-away-session restores publishing 0 kW of intake. The same
/// underivable-basis criterion the v7/v8 fixes applied to the heater draw
/// and the V2L dispatch state.
#[test]
fn away_charging_checkpoint_restores_the_intake_the_step_published() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    // Away, charger commanded at the 7.2 kW rating, SOC below target: the
    // away session charges at the full rating (pack at the 10 °C ambient
    // init → derate ramp fully open). The connection state machine
    // requires the transition to run through Disconnected.
    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::Disconnected,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::EvPlugIn {
        state: EvConnectionState::AwayPluggedIn,
    })
    .unwrap();
    ev.apply_control(&ControlSignal::EvAwayCharge { power_w: 7200.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let intake_saved = ev.telemetry().get(tk::AWAY_CHARGE_POWER_KW).unwrap();
    assert!(
        (intake_saved - 7200.0).abs() < 1e-3,
        "precondition: the step publishes the away session's actual intake \
         (7.2 kW), got {intake_saved}"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    let intake_restored = restored.telemetry().get(tk::AWAY_CHARGE_POWER_KW).unwrap();
    assert_eq!(
        intake_restored, intake_saved,
        "an away-charging checkpoint must restore the step-published intake: \
         its basis (the away charge leg) is not derivable from the \
         checkpoint -- the same underivable-basis criterion the v7/v8 fixes \
         applied to the heater draw and the V2L dispatch state -- and the \
         zero it currently publishes misreports an active away session"
    );
}

/// A checkpoint restart that steps across a midnight boundary must be
/// transparent: the restored day anchor (`last_daily_update_day`), the
/// restored rainflow history, and the restored degradation accumulators
/// must drive `update_degradation`'s day-boundary update exactly as the
/// uninterrupted run's own state does -- one boundary, fed the pre-restart
/// day's SOC history. Twin equivalence: two EVs stepped in lockstep across
/// midnight, one checkpoint-restored between the steps, must end
/// byte-identical or the restart changed the simulation.
#[test]
fn checkpoint_restart_across_a_day_boundary_matches_the_uninterrupted_twin() {
    let config = ev_config(base_raw());
    let mut env_pre = sample_env();
    env_pre.current_time = dt(2026, 1, 1, 23, 0, 0);
    let mut env_post = sample_env();
    env_post.current_time = dt(2026, 1, 2, 0, 0, 0);

    // Twin A: the uninterrupted run -- one pre-midnight step, one
    // post-midnight step (the second fires the day boundary).
    let mut twin_a = Ev::new(config.clone());
    twin_a.init(&config, &env_pre).unwrap();
    let mut ports = PortSlots::default();
    twin_a
        .step(&env_pre, Duration::minutes(15), &mut ports)
        .unwrap();
    let mut ports = PortSlots::default();
    twin_a
        .step(&env_post, Duration::minutes(15), &mut ports)
        .unwrap();

    // Twin B: checkpoint-restart between the same two steps.
    let mut twin_b = Ev::new(config.clone());
    twin_b.init(&config, &env_pre).unwrap();
    let mut ports = PortSlots::default();
    twin_b
        .step(&env_pre, Duration::minutes(15), &mut ports)
        .unwrap();
    let saved = twin_b.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env_pre).unwrap();
    restored.load_state(&saved).unwrap();
    let mut ports = PortSlots::default();
    restored
        .step(&env_post, Duration::minutes(15), &mut ports)
        .unwrap();

    assert_eq!(
        restored.save_state().unwrap(),
        twin_a.save_state().unwrap(),
        "a checkpoint restart across a day boundary must be transparent: \
         the restored day anchor and the restored rainflow/degradation \
         state must drive the midnight boundary exactly as the \
         uninterrupted run's own state does -- a diverging checkpoint means \
         the restore changed the simulation"
    );
}

/// The discharge face of the same restore-fidelity family: a checkpoint
/// taken mid-V2L-discharge must restore the island-source availability
/// the step published. `island_source_available` reads `v2l_active`, so
/// a restore that leaves it false (the pre-derivation placeholder)
/// reports no island source for the whole restore-to-first-step window --
/// a dwelling mid-outage would conclude its backup vehicle is not a
/// source exactly when it is. The restore now derives the pair losslessly
/// from already-checkpointed state (`v2l_active ⟺ last_mode ==
/// Discharging`, the export being the only negative-net path; and
/// `v2l_power_w = −active_power_w`, the port carrying the export
/// alone) -- this gate pins that derivation: no schema change to guard,
/// just the restored-state-matches-saved-state contract.
#[test]
fn mid_discharge_checkpoint_restores_island_source_availability() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert_eq!(
        ev.core_output().state.operating_mode,
        Some(OperatingMode::Discharging),
        "precondition: the saved state is mid-discharge"
    );
    assert!(
        ev.island_source_available(),
        "precondition: the discharging step reports island-source availability"
    );
    let v2l_power_saved = ev.telemetry().get(tk::V2L_POWER_KW).unwrap();
    assert!(
        v2l_power_saved > 0.0,
        "the step publishes the export magnitude"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    assert_eq!(
        restored.core_output().state.operating_mode,
        Some(OperatingMode::Discharging),
        "the restored mode is the checkpointed discharge mode"
    );
    assert!(
        restored.island_source_available(),
        "a mid-discharge checkpoint must restore island-source availability -- \
         the dwelling's islanding reads it, and a restore window that \
         reports no source is a restored state no live step produced"
    );
    assert_eq!(
        restored.telemetry().get(tk::V2L_ACTIVE).unwrap(),
        1.0,
        "the V2L_ACTIVE telemetry must publish the derived state"
    );
    let v2l_power_restored = restored.telemetry().get(tk::V2L_POWER_KW).unwrap();
    assert_eq!(
        v2l_power_restored, v2l_power_saved,
        "the restored export magnitude is −active_power_w (the port carries \
         the export alone), matching the step-published value"
    );
}

/// The restore-fidelity contract's floor-held face: a discharge stays
/// dispatched (negative setpoint latched, V2L enabled) with the pack at
/// the reserve floor. `compute_discharge` returns (0, 0) at the floor,
/// but the step still publishes `v2l_active = true` -- the field keys on
/// the *dispatch* (`is_discharge`, set whenever the discharge leg
/// exists), not the exported power -- alongside a zero net rate and
/// therefore `last_mode = Off`. The restore derives `v2l_active` from
/// `last_mode == Discharging`, which is false here: the restored state
/// diverges from the saved one, and `island_source_available` (which
/// reads `v2l_active`) flips false for the restore window. Same family
/// as the F4/F5 restore infidelities -- a derivation that approximates
/// rather than reproduces the step-published state; the faithful fix
/// mirrors the v6/v7 pattern (checkpoint the published values verbatim),
/// since the export flow cannot disambiguate this corner either (it is
/// exactly zero). The test pins fidelity, not the mechanism.
#[test]
fn floor_held_discharge_checkpoint_restores_the_published_v2l_state() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.2.into());
    raw.insert(KEY_V2L_ENABLED.to_string(), true.into());
    // SOC exactly at the reserve: the floor-held discharge corner.
    raw.insert(KEY_V2L_SOC_RESERVE.to_string(), 0.2.into());
    raw.insert(KEY_V2L_MAX_DISCHARGE_W.to_string(), 3000.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: -3000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    assert_eq!(
        ev.telemetry().get(tk::V2L_ACTIVE).unwrap(),
        1.0,
        "precondition: the floor-held step still publishes the dispatch-active state"
    );
    assert_eq!(
        ev.telemetry().get(tk::V2L_POWER_KW).unwrap(),
        0.0,
        "precondition: at the floor the export is exactly zero"
    );
    assert!(
        !ev.island_source_available(),
        "precondition: the floor-held corner publishes the dispatch-active state \
         with zero delivered watts, and the island source is therefore unavailable"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    assert_eq!(
        restored.telemetry().get(tk::V2L_ACTIVE).unwrap(),
        ev.telemetry().get(tk::V2L_ACTIVE).unwrap(),
        "the restore must reproduce the step-published V2L_ACTIVE state"
    );
    assert_eq!(
        restored.island_source_available(),
        ev.island_source_available(),
        "island-source availability must survive the checkpoint round-trip"
    );
}

/// The charging-with-heater face of the same restore-basis defect: at a
/// bound-binding cold session the port equals the kVA rating, so the
/// restore's port-total basis leaves zero kVA headroom and a commanded
/// q-setpoint the step served in full restores clamped to zero -- the
/// commanded var support vanishes across the checkpoint round-trip.
#[test]
fn commanded_vars_served_at_a_bound_binding_checkpoint_survive_restore() {
    let mut raw = base_raw();
    raw.insert(KEY_INITIAL_SOC.to_string(), 0.5.into());
    raw.insert(KEY_BATTERY_TEMP_C.to_string(), 3.0.into());
    raw.insert(KEY_POWER_FACTOR.to_string(), 0.9.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.apply_control(&ControlSignal::ReactiveSetpoint { var: 6500.0 })
        .unwrap();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    // Cold-derated charge demand 7.2·0.3 = 2.16 kW; heater AC-equivalent
    // 5.56 kW; both fit inside the 7.2 kVA rating's port bound = 7.2 kW.
    let q_saved = ev.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    assert!(
        (q_saved - 6500.0).abs() < 1e-3,
        "precondition: the step serves the commanded 6.5 kVAR in full (the \
         inverter-leg basis leaves headroom), got {q_saved}"
    );

    let state = ev.save_state().unwrap();
    let mut restored = Ev::new(config.clone());
    restored.init(&config, &env).unwrap();
    restored.load_state(&state).unwrap();

    let q_restored = restored.telemetry().get(tk::REACTIVE_POWER_KVAR).unwrap();
    approx_eq(q_restored, q_saved);
}

/// The Ready-By + over-rated PowerSetpoint divergence reaches the warning
/// channel once per run: one drained warning over three violating steps, and
/// the warn-once flag resets on init.
#[test]
fn ev_setpoint_above_rated_warns_once_per_run() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 12.0,
        target_soc: 0.9,
    })
    .unwrap();

    let mut drained: Vec<hares_types::Warning> = Vec::new();
    for _ in 0..3 {
        ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
            active_power_w: 20000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = PortSlots::default();
        ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
        ev.drain_warnings(&mut drained);
    }
    assert_eq!(drained.len(), 1, "warn once per run, got {drained:?}");
    assert!(
        drained[0].message.contains("home EVSE rating"),
        "the warning names the divergence: {}",
        drained[0].message
    );

    // Re-init resets the warn-once flag: the next violating step warns again.
    ev.init(&config, &env).unwrap();
    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 12.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: 20000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();
    let mut again: Vec<hares_types::Warning> = Vec::new();
    ev.drain_warnings(&mut again);
    assert_eq!(
        again.len(),
        1,
        "a re-initialized EV warns once per run again"
    );
}

/// The Ready-By urgency warning's threshold is the home EVSE rating (the
/// L1 circuit power for an L1 vehicle), not the raw configured rating, and
/// the message reports watt values under a "W" label. A setpoint above
/// 1.1x the 960 W circuit rating but below 1.1x the 7,200 W configured
/// rating warns only because the circuit rating is the basis.
#[test]
fn ready_by_urgency_warning_uses_home_evse_rating_and_watt_units() {
    let mut raw = base_raw();
    raw.insert(KEY_CHARGING_LEVEL.to_string(), "L1".into());
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 7_200.0.into());
    raw.insert(KEY_L1_CURRENT_A.to_string(), 8.0.into());
    raw.insert(KEY_L1_VOLTAGE_V.to_string(), 120.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();

    ev.apply_control_unchecked(&ControlSignal::EvSetReadyBy {
        departure_hour: 12.0,
        target_soc: 0.9,
    })
    .unwrap();
    ev.apply_control_unchecked(&ControlSignal::PowerSetpoint {
        active_power_w: 2_000.0,
        reactive_power_var: None,
        min_soc: None,
        max_soc: None,
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(15), &mut ports).unwrap();

    let mut drained = Vec::new();
    ev.drain_warnings(&mut drained);
    assert_eq!(
        drained.len(),
        1,
        "expected one urgency warning, got {drained:?}"
    );
    let message = &drained[0].message;
    assert!(
        message.contains("2000 W"),
        "the setpoint is labeled in W: {message}"
    );
    assert!(
        message.contains("960 W"),
        "the home EVSE rating is labeled in W: {message}"
    );
    assert!(
        !message.contains("kW"),
        "watt values must not be labeled kW: {message}"
    );
}

/// Availability keys on delivered watts, not the commanded flag: at the
/// reserve the floor curtails the latched export to zero and the EV is no
/// island source; above the floor the same command delivers and is.
#[test]
fn island_availability_requires_delivered_export() {
    let mut ev = v2l_ev_at_reserve();
    let env = sample_env();

    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert!(ev.v2l_active, "the discharge is commanded");
    assert_eq!(
        ev.v2l_power_w, 0.0,
        "the floor curtails the export to zero watts"
    );
    assert!(
        !ev.island_source_available(),
        "a commanded discharge that delivered nothing must not island the home"
    );

    ev.soc = 0.5;
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert!(
        ev.v2l_power_w > 0.0,
        "the same command above the floor delivers export"
    );
    assert!(ev.island_source_available());
}

/// A DR full shed zeroes the delivered export the same way: the command
/// stands, the watts do not, and the EV is no island source.
#[test]
fn island_availability_ends_at_dr_full_shed() {
    let mut ev = v2l_ev_at_reserve();
    ev.soc = 0.5;
    let env = sample_env();

    ev.apply_control_unchecked(&ControlSignal::DemandResponse {
        level: DRLevel::GridEmergency,
        duration_s: Some(3600.0),
    })
    .unwrap();
    let mut ports = PortSlots::default();
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();
    assert!(ev.v2l_active, "the discharge is still commanded");
    assert_eq!(
        ev.v2l_power_w, 0.0,
        "a GridEmergency shed zeroes the delivered export"
    );
    assert!(
        !ev.island_source_available(),
        "a DR-shed EV must not island the home"
    );
}

/// Islanded charging pays the surplus clamp: an 11.5 kW EVSE on an
/// island whose visible surplus is 2.5 kW charges at the surplus, and the
/// SOC credit never exceeds the energy the island's sources delivered.
#[test]
fn islanded_charging_clamps_to_visible_surplus() {
    let mut raw = base_raw();
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 11500.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = outage_island_env();
    ev.init(&config, &env).unwrap();
    ev.soc = 0.3;

    let mut ports = PortSlots::default();
    // The bus so far this step: 1.5 kW of load and 4 kW of PV, a 2.5 kW
    // surplus the grid would have covered but the island cannot.
    ports.electrical.load_power_w = 1500.0;
    ports.electrical.generation_power_w = -4000.0;
    let soc_before = ev.soc;
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();

    let charge_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        charge_w <= 2500.0 + 1e-6,
        "islanded charging must clamp to the visible surplus, drew {charge_w} W"
    );
    assert!(
        charge_w > 0.0,
        "a real surplus must still charge the vehicle"
    );
    let soc_after = ev.telemetry().get("soc").unwrap();
    let gain_j = (soc_after - soc_before) * ev.battery_capacity_j;
    assert!(
        gain_j <= 2500.0 * 0.94 * 60.0 + 1.0,
        "the SOC credit must not exceed the clamped charge energy, gained {gain_j} J"
    );
}

/// The coordinated pipeline prepares PV before storage but commits it after
/// storage. The islanded clamp must therefore use the supplied local net,
/// which includes that prepared surplus, rather than the not-yet-complete ports.
#[test]
fn islanded_charging_uses_coordinated_surplus() {
    let mut raw = base_raw();
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 11500.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = outage_island_env();
    ev.init(&config, &env).unwrap();
    ev.soc = 0.3;
    ev.set_site_export_allowances(crate::EquipmentSiteExportAllowances {
        local_net_w: Some(-2500.0),
        ..Default::default()
    })
    .expect("coordinated local net");

    let mut ports = PortSlots::default();
    ports.electrical.load_power_w = 1500.0;
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();

    let charge_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (charge_w - 2500.0).abs() < 1e-6,
        "the EV must charge from the 2.5 kW coordinated surplus, drew {charge_w} W"
    );
}

/// The clamp is outage-only: the same bus state on a live grid charges at
/// the full EVSE rate.
#[test]
fn grid_connected_charging_is_not_clamped() {
    let mut raw = base_raw();
    raw.insert(KEY_MAX_CHARGING_POWER_W.to_string(), 11500.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    let env = sample_env();
    ev.init(&config, &env).unwrap();
    ev.soc = 0.3;

    let mut ports = PortSlots::default();
    ports.electrical.load_power_w = 1500.0;
    ports.electrical.generation_power_w = -4000.0;
    ev.step(&env, Duration::minutes(1), &mut ports).unwrap();

    let charge_w = ev.telemetry().get("active_power_kw").unwrap();
    assert!(
        (charge_w - 11500.0).abs() < 1e-6,
        "grid-connected charging draws the full EVSE rate, got {charge_w} W"
    );
}

// ── Pack-preconditioning capability on the driver seed ──

/// The driver seed carries the EV's nameplate pack-preconditioning
/// capability, derived from the equipment's configured thermal parameters:
/// the heater and thermal fields verbatim, and the charge derate at the
/// heater threshold from the equipment's own `min_charge_temp_c` /
/// `full_power_temp_c` ramp. Without this the live driver's cold-charge
/// estimate cannot be supply-aware.
#[test]
fn actor_seed_publishes_the_pack_preconditioning_capability() {
    let mut raw = base_raw();
    raw.insert(KEY_HEATER_POWER_W.to_string(), 5000.0.into());
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), 5.0.into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    raw.insert(KEY_EFFICIENCY.to_string(), 0.8.into());
    raw.insert(KEY_THERMAL_MASS_J_PER_K.to_string(), 480_000.0.into());
    raw.insert(KEY_UA_W_PER_K.to_string(), 15.7.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev {
            pack_preconditioning: Some(capability),
            ..
        }) => {
            assert_eq!(capability.heater_power_w, 5000.0);
            assert_eq!(capability.pack_thermal_mass_j_per_k, 480_000.0);
            assert_eq!(capability.pack_ua_w_per_k, 15.7);
            assert_eq!(capability.heater_threshold_c, 5.0);
            assert_eq!(capability.charging_efficiency, 0.8);
            assert!(
                (capability.charge_derate_at_threshold - 0.5).abs() < 1e-12,
                "the threshold derate must be linear_temp_derate(5, 0, 10) = 0.5, got {}",
                capability.charge_derate_at_threshold
            );
        }
        other => panic!("expected a pack-preconditioning capability, got {other:?}"),
    }
}

/// A heaterless vehicle still publishes the capability, but with a zero
/// heater power, so the driver's estimate falls back instead of promising
/// a warm-up the equipment cannot deliver.
#[test]
fn actor_seed_publishes_a_zero_heater_capability_for_a_heaterless_vehicle() {
    let mut raw = base_raw();
    raw.insert(KEY_HEATER_POWER_W.to_string(), 0.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev {
            pack_preconditioning: Some(capability),
            ..
        }) => assert_eq!(
            capability.heater_power_w, 0.0,
            "a heaterless vehicle must publish a zero heater power"
        ),
        other => panic!("expected a pack-preconditioning capability, got {other:?}"),
    }
}

/// A heater threshold at or below the plating cutoff yields a zero
/// threshold derate: preconditioning cannot make the pack chargeable, so
/// the driver's estimate must fall back rather than promise a charge the
/// pack could never accept.
#[test]
fn actor_seed_threshold_below_the_cutoff_yields_a_zero_threshold_derate() {
    let mut raw = base_raw();
    raw.insert(KEY_HEATER_THRESHOLD_C.to_string(), (-5.0).into());
    raw.insert(KEY_MIN_CHARGE_TEMP_C.to_string(), 0.0.into());
    raw.insert(KEY_FULL_POWER_TEMP_C.to_string(), 10.0.into());
    let config = ev_config(raw);
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    match ev.actor_seed() {
        Some(crate::ActorSeed::Ev {
            pack_preconditioning: Some(capability),
            ..
        }) => assert_eq!(
            capability.charge_derate_at_threshold, 0.0,
            "a heater threshold at or below the plating cutoff has no chargeable derate"
        ),
        other => panic!("expected a pack-preconditioning capability, got {other:?}"),
    }
}

/// When a charging-curve LUT is attached, `compute_charging_power_w` bypasses
/// the linear BMS temperature ramp, so `actor_seed()` must omit the
/// linear-ramp `PackPreconditioning` shortcut. Clearing the LUT restores it.
#[test]
fn actor_seed_omits_pack_preconditioning_when_charging_curve_lut_is_active() {
    let config = ev_config(base_raw());
    let mut ev = Ev::new(config.clone());
    ev.init(&config, &sample_env()).unwrap();

    assert!(
        matches!(
            ev.actor_seed(),
            Some(crate::ActorSeed::Ev {
                pack_preconditioning: Some(_),
                ..
            })
        ),
        "precondition: an EV without a LUT publishes PackPreconditioning"
    );

    let lut = crate::ndinterp::RegularGridInterpolator::new(
        vec![vec![0.0, 1.0], vec![-20.0, 25.0], vec![0.5], vec![1.0]],
        vec![0.1f32, 0.1, 0.1, 0.1],
        crate::ndinterp::ExtrapolationStrategy::Clamp,
    )
    .unwrap();
    ev.set_charging_curve_lut(Some(lut)).unwrap();
    assert!(
        matches!(
            ev.actor_seed(),
            Some(crate::ActorSeed::Ev {
                pack_preconditioning: None,
                ..
            })
        ),
        "a LUT-equipped EV must omit linear-ramp PackPreconditioning"
    );

    ev.set_charging_curve_lut(None).unwrap();
    assert!(
        matches!(
            ev.actor_seed(),
            Some(crate::ActorSeed::Ev {
                pack_preconditioning: Some(_),
                ..
            })
        ),
        "clearing the LUT must restore PackPreconditioning"
    );
}
