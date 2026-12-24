//! Actor model for control decision-making.
//!
//! Actors are decision-makers (occupants, thermostats, grid operators, DR programs)
//! that push commands to equipment via control channels. Actors never directly
//! mutate environment or equipment state--they only emit [`DispatchRequest`]s
//! that flow through the `ControlDispatcher`.
//!
//! # Key Principles
//!
//! 1. **Equipment is self-contained** with internal schedules and control logic.
//! 2. **Actors only dispatch ControlSignals** -- they never directly mutate state.
//! 3. **Equipment receives signals and adjusts internal operational state**.
//! 4. **Config is separate from control signals.** Config sets up equipment at init time.

use std::collections::HashMap;
use std::sync::Arc;

use hares_control::{DispatchRequest, DispatchTarget};
use hares_equipment::{Equipment, PackPreconditioning};
use hares_types::{
    BusId, ControlCapabilities, EnvironmentState, EquipmentDescriptor, EquipmentId, HaresError,
    Telemetry, TelemetryField, ThermostatAxes, ZoneId,
};

/// What an actor reads about one equipment when its bindings resolve.
#[derive(Clone, Copy, Debug)]
pub struct ActorEquipment<'a> {
    pub descriptor: &'a EquipmentDescriptor,
    /// The equipment's configured electrical input bus.
    pub electrical_bus_id: BusId,
    /// Its explicitly backed output buses, or `None` for whole-home or
    /// non-source equipment, as declared by `Equipment::backed_buses`.
    pub backed_buses: Option<&'a [BusId]>,
    /// Whether this equipment is an inline UPS whose live-input path must
    /// remain pass-through rather than accepting an automatic BMS owner.
    pub bypass_mode: bool,
    /// The setpoints its thermostat serves, as the equipment declares them.
    pub thermostat_axes: Option<ThermostatAxes>,
    /// The EV's nameplate pack-preconditioning capability when the equipment
    /// publishes one from its `Equipment::pack_preconditioning()` (`None` for
    /// non-EV equipment and for LUT-equipped EVs whose charging curve bypasses
    /// the linear temperature ramp).
    pub pack_preconditioning: Option<PackPreconditioning>,
}

/// One target an actor dispatches to, with the control capabilities the
/// equipment it addresses must declare to accept every signal the actor
/// sends it.
#[derive(Clone, Debug, PartialEq)]
pub struct ActorTarget {
    pub target: DispatchTarget,
    pub required: ControlCapabilities,
}

/// What state changes an actor subscribes to. Empty = polled every step.
///
/// Dwelling can use these to skip actors whose interests haven't fired,
/// reducing decision calls ~60x for sparse actors at 1-min resolution.
#[derive(Clone, Debug, PartialEq)]
pub enum ActorInterest {
    /// Default polling -- actor's `decide()` is called every timestep.
    EveryStep,
    /// Trigger when a zone temperature changes by more than `threshold_c`.
    ZoneTemperatureDelta { zone: ZoneId, threshold_c: f64 },
    /// Trigger when an equipment's mode changes.
    EquipmentModeChange { target: DispatchTarget },
    /// Trigger at a specific hour of day (0-23).
    TimeOfDay { hour: u8 },
    /// Trigger when price signal changes.
    PriceSignalChange,
}

/// Actor trait for decision-makers that emit control signals.
///
/// Implementations must be `Send + Sync` for thread-safe simulation.
/// The `decide()` method receives a pre-allocated output buffer to avoid
/// per-step allocations in the hot loop.
/// Holds the requests an actor just emitted to its declaration: every
/// request addressed to one of its [`Actor::dispatch_targets`] must require
/// only capabilities that target declares, the set every roster change
/// checks the target against. Requests to other targets are not its to
/// declare.
///
/// The dwelling calls this after every decision and fails the step on
/// `Err`; the built-in actors also assert it where they emit, so their own
/// unit tests hold their declarations to every signal they send.
///
/// # Errors
///
/// `HaresError::Control` naming the actor and the undeclared capability.
pub(crate) fn check_declared_signals(
    actor: &dyn Actor,
    requests: &[DispatchRequest],
) -> Result<(), HaresError> {
    let targets = actor.dispatch_targets();
    if targets.is_empty() {
        return Ok(());
    }
    for request in requests {
        let required = request.signal.required_capability();
        let mut declared = targets
            .iter()
            .filter(|t| t.target == request.target)
            .peekable();
        if declared.peek().is_some() && !declared.any(|t| t.required.contains(required)) {
            return Err(HaresError::Control(format!(
                "actor '{}' sent {:?} a signal requiring {required:?}, which its declared \
                 control capabilities omit",
                actor.name(),
                request.target,
            )));
        }
    }
    Ok(())
}

pub trait Actor: Send + Sync + 'static {
    /// Returns the actor's name for logging and diagnostics.
    fn name(&self) -> &str;

    /// Every target this actor dispatches to, each with the control
    /// capabilities it requires.
    ///
    /// A roster change (equipment removed, cleared or replaced) that takes
    /// away every unit a target addresses (by name, or by end use including
    /// a unit whose thermostat serves that end use's setpoint), or every
    /// such unit that declares those capabilities, evicts the actor and
    /// records a dwelling warning counted in
    /// [`crate::RunHealth::evicted_actors`]: an actor without its
    /// equipment is an orphan whose every signal would be rejected, and
    /// whose survival would block re-adding a same-named replacement. The
    /// dwelling also fails the step when the actor sends a target a signal
    /// whose capability its declaration omits, so the declaration always
    /// covers what the actor sends. Default: none, for actors that dispatch
    /// to no fixed equipment.
    fn dispatch_targets(&self) -> &[ActorTarget] {
        &[]
    }

    /// Seeds a freshly registered actor from the live equipment when it
    /// joins after step 0. Equipment-bound actors override this when their
    /// constructor's initial decision state would otherwise replay a plan
    /// into the already-elapsed day. Default: no-op.
    fn initialize_mid_run(&mut self, _equipment: &[&dyn Equipment], _env: &EnvironmentState) {}

    /// Re-resolve this actor's equipment binding against the dwelling's
    /// live name→id map.
    ///
    /// Called by the dwelling on every identity refresh — actor
    /// registration, and any equipment add/remove/replace — so an actor
    /// bound to equipment by name always reads its equipment's *current*
    /// `EquipmentId`. Without the re-resolution, an actor's cached id goes
    /// stale the moment its target equipment is replaced (the replacement
    /// receives a new never-reused id) and the actor silently reads the
    /// old id's core output — the observation-misbinding class this
    /// dwelling's identity contract exists to prevent. The map lookup
    /// missing is the documented "operate without SOC feedback" mode,
    /// recoverable on a later refresh once the named equipment exists.
    ///
    /// Runs after a roster change is committed, so it must not panic: a
    /// missing name is a state to record, never a reason to unwind.
    ///
    /// Default: no-op — actors that are not bound to exactly one equipment
    /// by name have nothing to resolve.
    fn resolve_equipment_id(&mut self, _equipment_id_by_name: &HashMap<String, EquipmentId>) {}

    /// Checks the actor's targets against the prospective equipment of
    /// every roster change it survives (an actor registered or supplied,
    /// equipment added, removed or replaced), so the dwelling refuses a
    /// change that would leave the actor a target it cannot act on. A
    /// change that takes a target's equipment away evicts the actor before
    /// this check (see [`Self::dispatch_targets`]), so a removal is never
    /// refused here.
    ///
    /// Default: accepts. Actors that do not depend on what their targets
    /// are have nothing to check.
    fn validate_equipment(&self, _equipment: &[ActorEquipment<'_>]) -> Result<(), HaresError> {
        Ok(())
    }

    /// Re-read what the dwelling's equipment is, on the same identity
    /// refreshes as [`Self::resolve_equipment_id`].
    ///
    /// Default: no-op. Actors that do not depend on what their targets are
    /// have nothing to read.
    fn resolve_equipment(&mut self, _equipment: &[ActorEquipment<'_>]) {}

    /// Declares what state changes this actor cares about.
    ///
    /// Default: empty (polled every step). When the dwelling implements
    /// interest-based filtering, actors with declared interests are only
    /// called when relevant state changes occur.
    fn interests(&self) -> &[ActorInterest] {
        &[]
    }

    /// Called once per timestep (or when interests trigger).
    ///
    /// Pushes dispatch requests into the pre-allocated buffer.
    /// **MUST NOT allocate** -- use the provided buffer only.
    ///
    /// # Arguments
    ///
    /// * `env` - Current environment state (weather, zone temps, grid state).
    /// * `out` - Pre-allocated output buffer to append dispatch requests to.
    fn decide(&mut self, env: &EnvironmentState, out: &mut Vec<DispatchRequest>);

    /// Whether the actor is in a healthy state suitable for decision-making.
    ///
    /// An unhealthy actor has encountered an unrecoverable error — e.g. a Python
    /// exception during `decide()` — and its dispatch output must not be trusted.
    /// The engine should skip unhealthy actors and, in checked builds, abort the
    /// simulation.
    ///
    /// Default: `true` (Rust-native actors have no external failure path by default).
    fn healthy(&self) -> bool {
        true
    }

    /// Why this actor is unhealthy, carried into the step error. `None` when
    /// healthy or when the actor has no cause to name.
    fn health_detail(&self) -> Option<&str> {
        None
    }

    /// Called after Independent-stage equipment (including PV) has stepped
    /// but before Electrical-stage equipment (including battery) steps.
    ///
    /// Allows the actor to revise its decision based on actual (not prior-step)
    /// PV generation. The dwelling loop gates this behind a configurable
    /// timestep threshold (default: ≥ 5 minutes). Default implementation
    /// is a no-op.
    ///
    /// # Arguments
    ///
    /// * `pv_w` - Actual PV generation from current-step Independent equipment
    ///   ports (W, SI), positive = producing.
    /// * `env` - Current environment state.
    /// * `out` - Pre-allocated output buffer to append revised dispatch requests to.
    fn adjust_for_pv(
        &mut self,
        _pv_w: f64,
        _env: &EnvironmentState,
        _out: &mut Vec<DispatchRequest>,
    ) {
    }

    /// Declares every telemetry key the actor publishes, typed: the
    /// catalogue builds the actor's `actor:{name}:{key}` columns from this,
    /// the actor's `Telemetry` is built and sealed from it
    /// (`Telemetry::from_fields`), and registration rejects an actor whose
    /// telemetry holds a key these declarations omit. Required: an actor
    /// that publishes nothing declares nothing.
    fn output_variables(&self) -> &[TelemetryField];

    /// Returns a reference to the actor's telemetry, or `None` if the actor
    /// has no observable internal state.
    ///
    /// The default returns `None`. Actors that hold observable decision
    /// state (presence, setpoint, BMS action, DV compliance, EV SoC/phase)
    /// override this to return `Some(&self.telemetry)`.
    fn telemetry(&self) -> Option<&Telemetry> {
        None
    }

    /// Re-derives this actor's random stream from the dwelling's generator
    /// key `seed`: the stream nonce construction assigned is kept, the
    /// generator starts at its start (word position zero). The dwelling
    /// calls it only on the actors it recorded as holding a
    /// dwelling-derived stream; the default refuses, so a seeded actor
    /// that does not implement it fails the reseed naming the component
    /// instead of silently keeping its old stream.
    fn reseed(&mut self, seed: [u8; 32]) -> Result<(), HaresError> {
        let _ = seed;
        Err(HaresError::Control(
            "this actor holds no reseedable random stream (the default Actor::reseed)".to_string(),
        ))
    }

    /// The actor's current random-stream state (the generator key, the
    /// stream nonce, the word position), read back for the reproducibility
    /// checks. `None` for an actor the dwelling seeded no stream into.
    fn rng_stream_state(&self) -> Option<hares_types::rng::RngStreamState> {
        None
    }

    /// Serializes the actor's mutable decision-state into an opaque blob for
    /// checkpointing. Actors with no mutable state return an empty `Vec`.
    fn save_state(&self) -> Result<Vec<u8>, HaresError> {
        Ok(Vec::new())
    }

    /// Restores the actor's mutable decision-state from a previously saved
    /// opaque blob. Actors with no mutable state perform a no-op.
    fn load_state(&mut self, _data: &[u8]) -> Result<(), HaresError> {
        Ok(())
    }

    /// Schema version of the blob returned by [`Actor::save_state`].
    ///
    /// Bump whenever the serialized shape of that blob changes — a field
    /// added, removed, or retyped. The dwelling records this version beside
    /// the blob in every checkpoint and validates it before calling
    /// [`Actor::load_state`], so a blob written by a build whose schema
    /// differs is rejected at the checkpoint boundary with an error naming
    /// the actor and both versions, rather than surfacing as a postcard
    /// decode failure deep inside `load_state`. This mirrors the equipment
    /// side's per-equipment `checkpoint_version()` / `load_versioned`
    /// contract (`hares-equipment/src/serial.rs`); the dwelling-level
    /// `CHECKPOINT_VERSION` remains the gate for the checkpoint file as a
    /// whole.
    ///
    /// Default: `1`, the first versioned schema of this actor.
    fn checkpoint_version(&self) -> u32 {
        1
    }

    /// Returns the actor's RNG (seed, stream) pair, or `None` if the actor
    /// is deterministic or uses a non-standard RNG scheme.
    fn rng_pair(&self) -> Option<([u8; 32], u64)> {
        None
    }
}

pub mod testing {
    //! Test helpers for actor development.
    //!
    //! These utilities simplify actor testing by providing sensible defaults
    //! and assertion helpers for dispatch requests.
    //!
    //! Available for downstream actor implementations to use in their own tests.

    use hares_control::{DispatchRequest, DispatchTarget, PriorityTier};
    use hares_types::{ControlSignal, EndUse, ZoneId, ZoneState};

    use super::*;

    /// Builder for [`EnvironmentState`] with sensible defaults for actor testing.
    pub struct TestEnvBuilder {
        zone_temp_c: f64,
        outdoor_temp_c: f64,
        hour: u8,
        date: Option<(i32, u32, u32)>,
        weather: Option<hares_types::WeatherState>,
        price_signal: hares_types::PriceSignal,
        electrical: hares_types::ElectricalSummary,
        equipment_telemetry: std::collections::HashMap<String, Telemetry>,
    }

    impl TestEnvBuilder {
        /// Creates a new builder with default values (21°C indoor, 10°C outdoor, hour 12).
        pub fn new() -> Self {
            Self {
                zone_temp_c: 21.0,
                outdoor_temp_c: 10.0,
                hour: 12,
                date: None,
                weather: None,
                price_signal: Default::default(),
                electrical: Default::default(),
                equipment_telemetry: std::collections::HashMap::new(),
            }
        }

        /// Sets the indoor zone temperature.
        pub fn zone_temp(mut self, temp_c: f64) -> Self {
            self.zone_temp_c = temp_c;
            self
        }

        /// Sets the outdoor temperature.
        pub fn outdoor_temp(mut self, temp_c: f64) -> Self {
            self.outdoor_temp_c = temp_c;
            self
        }

        /// Sets the hour of day (0-23).
        pub fn hour(mut self, hour: u8) -> Self {
            self.hour = hour;
            self
        }

        /// Sets the price signal.
        pub fn with_price_signal(mut self, ps: hares_types::PriceSignal) -> Self {
            self.price_signal = ps;
            self
        }

        /// Sets the electrical summary.
        pub fn with_electrical(mut self, es: hares_types::ElectricalSummary) -> Self {
            self.electrical = es;
            self
        }

        /// Inserts equipment telemetry for testing actor equipment-state awareness.
        pub fn with_equipment_telemetry(
            mut self,
            name: impl Into<String>,
            telem: Telemetry,
        ) -> Self {
            self.equipment_telemetry.insert(name.into(), telem);
            self
        }

        /// Sets the weather state (overrides outdoor_temp_c).
        pub fn with_weather(mut self, ws: hares_types::WeatherState) -> Self {
            self.weather = Some(ws);
            self
        }

        /// Sets the date (year, month, day). Uses 2026-01-01 if not specified.
        pub fn date(mut self, year: i32, month: u32, day: u32) -> Self {
            self.date = Some((year, month, day));
            self
        }

        /// Builds the [`EnvironmentState`].
        pub fn build(self) -> EnvironmentState {
            use chrono::{Duration, FixedOffset, TimeZone};

            let (year, month, day) = self.date.unwrap_or((2026, 1, 1));
            let weather = self.weather.unwrap_or(hares_types::WeatherState {
                outdoor_temp_c: self.outdoor_temp_c,
                outdoor_humidity_ratio: 0.005,
                outdoor_wet_bulb_c: 7.0,
                outdoor_enthalpy_j_kg: 22_800.0,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 8.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 10.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
            });

            EnvironmentState {
                ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
                zones: vec![ZoneState {
                    id: ZoneId(1),
                    temperature_c: self.zone_temp_c,
                    humidity_ratio: 0.008,
                    volume_m3: 200.0,
                }],
                weather,
                grid: hares_types::GridState {
                    voltage_pu: 1.0,
                    frequency_hz: 60.0,
                    nominal_frequency_hz: 60.0,
                    island_bus_voltage_pu: None,
                    main_energized_fraction: 1.0,
                    sub_buses: Vec::new(),
                },
                schedule_row: None,
                unavailable_periods: hares_types::UnavailablePeriodState::default(),
                domains: hares_types::DomainSlots::default(),
                dst_offset_secs: 0,
                current_time: FixedOffset::east_opt(0)
                    .expect("offset")
                    .with_ymd_and_hms(year, month, day, self.hour as u32, 0, 0)
                    .single()
                    .expect("valid timestamp"),
                equipment_telemetry: self.equipment_telemetry,
                equipment_core: std::collections::HashMap::new(),
                time_res: Duration::minutes(1),
                price_signal: self.price_signal,
                electrical: self.electrical,
            }
        }
    }

    impl Default for TestEnvBuilder {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Creates a test environment with default values.
    pub fn test_env() -> TestEnvBuilder {
        TestEnvBuilder::new()
    }

    /// Asserts that dispatch requests contain a heating thermal setpoint.
    pub fn assert_is_heating(requests: &[DispatchRequest], expected_heating_c: f64) {
        let found = requests.iter().any(|req| {
            matches!(
                &req.signal,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(h),
                    ..
                } if (*h - expected_heating_c).abs() < 0.01
            )
        });
        assert!(
            found,
            "no heating setpoint at {}°C found in requests: {:?}",
            expected_heating_c, requests
        );
    }

    /// Asserts that dispatch requests contain a thermal setpoint targeting a specific temperature.
    pub fn assert_target_temp(requests: &[DispatchRequest], target_c: f64) {
        let found = requests.iter().any(|req| {
            matches!(
                &req.signal,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: Some(h),
                    ..
                } if (*h - target_c).abs() < 0.01
            ) || matches!(
                &req.signal,
                ControlSignal::ThermalSetpoint {
                    heating_setpoint_c: _,
                    cooling_setpoint_c: Some(c),
                    ..
                } if (*c - target_c).abs() < 0.01
            )
        });
        assert!(
            found,
            "no thermal setpoint targeting {}°C found in requests: {:?}",
            target_c, requests
        );
    }

    /// Asserts that dispatch requests target a specific equipment by name.
    pub fn assert_target_by_name(requests: &[DispatchRequest], name: &str) {
        let found = requests
            .iter()
            .any(|req| matches!(&req.target, DispatchTarget::ByName(n) if &**n == name));
        assert!(
            found,
            "no dispatch request targeting '{}' found in requests: {:?}",
            name, requests
        );
    }

    /// Asserts that dispatch requests target a specific end-use.
    pub fn assert_target_by_end_use(requests: &[DispatchRequest], end_use: EndUse) {
        let found = requests
            .iter()
            .any(|req| matches!(&req.target, DispatchTarget::ByEndUse(e) if *e == end_use));
        assert!(
            found,
            "no dispatch request targeting {:?} found in requests: {:?}",
            end_use, requests
        );
    }

    /// Asserts the count of dispatch requests.
    pub fn assert_request_count(requests: &[DispatchRequest], expected: usize) {
        assert_eq!(
            requests.len(),
            expected,
            "expected {} dispatch requests, got {}: {:?}",
            expected,
            requests.len(),
            requests
        );
    }

    /// Creates a heating setpoint dispatch request for testing.
    pub fn heating_setpoint_request(
        target_name: &str,
        heating_c: f64,
        priority: PriorityTier,
    ) -> DispatchRequest {
        DispatchRequest {
            target: DispatchTarget::ByName(Arc::from(target_name)),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: Some(heating_c),
                cooling_setpoint_c: None,
                deadband_c: None,
            },
            priority,
        }
    }

    /// Creates a cooling setpoint dispatch request for testing.
    pub fn cooling_setpoint_request(
        target_name: &str,
        cooling_c: f64,
        priority: PriorityTier,
    ) -> DispatchRequest {
        DispatchRequest {
            target: DispatchTarget::ByName(Arc::from(target_name)),
            signal: ControlSignal::ThermalSetpoint {
                heating_setpoint_c: None,
                cooling_setpoint_c: Some(cooling_c),
                deadband_c: None,
            },
            priority,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Timelike;
    use hares_control::PriorityTier;

    use super::testing::*;
    use super::*;

    struct TestActor {
        name: String,
        signals: Vec<DispatchRequest>,
    }

    impl TestActor {
        fn new(name: &str, signals: Vec<DispatchRequest>) -> Self {
            Self {
                name: name.to_string(),
                signals,
            }
        }
    }

    impl Actor for TestActor {
        fn name(&self) -> &str {
            &self.name
        }

        fn output_variables(&self) -> &[TelemetryField] {
            &[]
        }

        fn decide(&mut self, _env: &EnvironmentState, out: &mut Vec<DispatchRequest>) {
            // Move signals without cloning - TestActor is for single-use test scenarios
            out.extend(std::mem::take(&mut self.signals));
        }
    }

    #[test]
    fn actor_trait_name_returns_value() {
        let actor = TestActor::new("test_actor", vec![]);
        assert_eq!(actor.name(), "test_actor");
    }

    #[test]
    fn actor_trait_interests_default_empty() {
        let actor = TestActor::new("test_actor", vec![]);
        assert!(actor.interests().is_empty());
    }

    #[test]
    fn actor_trait_healthy_defaults_true() {
        let actor = TestActor::new("test_actor", vec![]);
        assert!(actor.healthy());
    }

    #[test]
    fn actor_trait_decide_emits_signals() {
        let env = test_env().build();
        let signal = heating_setpoint_request("HVAC", 20.0, PriorityTier::Schedule);
        let mut actor = TestActor::new("test_actor", vec![signal.clone()]);

        let mut out = Vec::new();
        actor.decide(&env, &mut out);

        assert_eq!(out.len(), 1);
        assert_eq!(out[0], signal);
    }

    #[test]
    fn test_env_builder_creates_valid_environment() {
        let env = test_env().zone_temp(22.0).outdoor_temp(5.0).hour(8).build();

        assert_eq!(env.zones[0].temperature_c, 22.0);
        assert_eq!(env.weather.outdoor_temp_c, 5.0);
        assert_eq!(env.current_time.hour(), 8);
    }

    #[test]
    fn assert_is_heating_finds_matching_signal() {
        let request = heating_setpoint_request("HVAC", 20.0, PriorityTier::Schedule);
        assert_is_heating(&[request], 20.0);
    }

    #[test]
    #[should_panic(expected = "no heating setpoint")]
    fn assert_is_heating_panics_on_mismatch() {
        let request = heating_setpoint_request("HVAC", 20.0, PriorityTier::Schedule);
        assert_is_heating(&[request], 25.0);
    }

    #[test]
    fn assert_target_by_name_finds_match() {
        let request = heating_setpoint_request("HVAC", 20.0, PriorityTier::Schedule);
        assert_target_by_name(&[request], "HVAC");
    }

    #[test]
    fn assert_request_count_validates_count() {
        let requests = vec![
            heating_setpoint_request("HVAC1", 20.0, PriorityTier::Schedule),
            cooling_setpoint_request("HVAC2", 24.0, PriorityTier::UserOverride),
        ];
        assert_request_count(&requests, 2);
    }
}
