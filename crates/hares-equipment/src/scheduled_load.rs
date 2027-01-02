//! Scheduled (deterministic) load equipment model.

use std::borrow::Cow;
use std::time::Duration;

use chrono::Datelike;
use hares_types::{
    BoundaryPolicy, BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities,
    CoreFlows, CoreOutput, CorePerformance, CoreState, ElectricPower, EndUse, EnvironmentState,
    EquipmentDescriptor, EquipmentId, ExecutionStage, FuelPower, FuelType, HaresError,
    OperatingMode, PortContribution, PortDeclaration, PortSlots, ScheduleSource, Telemetry,
    TelemetryField, TelemetrySlotCache, UsageGroup, telemetry_keys as tk,
    validate_usage_multiplier,
};
use serde::{Deserialize, Serialize};

use crate::config::constructor_equipment_id;
use crate::gain_fractions::{GainFractions, accumulate_zone_gain};
use crate::load_zone::resolve_load_zone;
use crate::raw_params::{ParamKind, RawParam};
use crate::schedule_helpers::{
    ScheduleSourceState, capture_schedule_source_state, parse_month_multipliers, parse_usize,
    parse_zone_id, restore_schedule_source_state,
};
use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};
const KEY_POWER_SCHEDULE_SOURCE: &str = "power_schedule_source";
const KEY_POWER_SCHEDULE_COL: &str = "power_schedule_col";
const KEY_POWER_PROFILE_MAX_W: &str = "power_profile_max_w";
const KEY_POWER_PROFILE_WEEKDAY: &str = "power_profile_weekday";
const KEY_POWER_PROFILE_WEEKEND: &str = "power_profile_weekend";
const KEY_POWER_PROFILE_MONTH: &str = "power_profile_month";
const KEY_POWER_CONSTANT_W: &str = "power_constant_w";
const KEY_GAS_SCHEDULE_SOURCE: &str = "gas_schedule_source";
const KEY_GAS_SCHEDULE_COL: &str = "gas_schedule_col";
const KEY_GAS_PROFILE_MAX: &str = "gas_profile_max_w";
const KEY_GAS_PROFILE_WEEKDAY: &str = "gas_profile_weekday";
const KEY_GAS_PROFILE_WEEKEND: &str = "gas_profile_weekend";
const KEY_GAS_PROFILE_MONTH: &str = "gas_profile_month";
const KEY_GAS_CONSTANT: &str = "gas_constant_w";

/// The schedule parameters a scheduled load reads, beside the ones every
/// raw-parameter load reads ([`crate::raw_params::SCHEDULED_LOAD`]).
pub(crate) const SCHEDULE_PARAMS: &[RawParam] = &[
    RawParam::key(KEY_POWER_SCHEDULE_SOURCE, ParamKind::Text),
    RawParam::key(KEY_POWER_SCHEDULE_COL, ParamKind::Number),
    RawParam::key(KEY_POWER_PROFILE_MAX_W, ParamKind::Number),
    RawParam::key(KEY_POWER_PROFILE_WEEKDAY, ParamKind::NumberList),
    RawParam::key(KEY_POWER_PROFILE_WEEKEND, ParamKind::NumberList),
    RawParam::key(KEY_POWER_PROFILE_MONTH, ParamKind::NumberList),
    RawParam::key(KEY_POWER_CONSTANT_W, ParamKind::Number),
    RawParam::key(KEY_GAS_SCHEDULE_SOURCE, ParamKind::Text),
    RawParam::key(KEY_GAS_SCHEDULE_COL, ParamKind::Number),
    RawParam::key(KEY_GAS_PROFILE_MAX, ParamKind::Number),
    RawParam::key(KEY_GAS_PROFILE_WEEKDAY, ParamKind::NumberList),
    RawParam::key(KEY_GAS_PROFILE_WEEKEND, ParamKind::NumberList),
    RawParam::key(KEY_GAS_PROFILE_MONTH, ParamKind::NumberList),
    RawParam::key(KEY_GAS_CONSTANT, ParamKind::Number),
];

/// The classes registered as scheduled loads, each with its end use.
pub(crate) const CLASSES: &[(&str, EndUse)] = &[
    ("Lighting", EndUse::LIGHTING),
    ("Plug Loads", EndUse::PLUG_LOADS),
    ("Other", EndUse::OTHER),
    ("Refrigerator", EndUse::REFRIGERATION),
    ("Freezer", EndUse::REFRIGERATION),
    ("MELs", EndUse::PLUG_LOADS),
    ("TV", EndUse::PLUG_LOADS),
    ("Well Pump", EndUse::OTHER),
    ("Pool Pump", EndUse::POOL_PUMP),
    ("Pool Heater", EndUse::POOL_HEATER),
    ("Spa Pump", EndUse::SPA_PUMP),
    ("Spa Heater", EndUse::SPA_HEATER),
    ("Gas Grill", EndUse::COOKING),
    // Gas Fireplace has no direct HPXML EndUse equivalent: it is neither
    // cooking, heating (it is decorative) nor an HPXML 4.2 §3 appliance
    // category, so it stays OTHER until the data dictionary gains a
    // fireplace end use.
    ("Gas Fireplace", EndUse::OTHER),
    ("Gas Lighting", EndUse::LIGHTING),
    ("Ceiling Fan", EndUse::CEILING_FAN),
    ("Indoor Lighting", EndUse::LIGHTING),
    ("Exterior Lighting", EndUse::LIGHTING),
    ("Basement Lighting", EndUse::LIGHTING),
    ("Garage Lighting", EndUse::LIGHTING),
];

fn slice_to_24(src: &[f64]) -> [f64; 24] {
    let mut arr = [0.0; 24];
    let n = src.len().min(24);
    arr[..n].copy_from_slice(&src[..n]);
    arr
}

fn slice_to_12(src: &[f64]) -> [f64; 12] {
    let mut arr = [1.0; 12];
    let n = src.len().min(12);
    arr[..n].copy_from_slice(&src[..n]);
    arr
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ScheduledLoadState {
    last_non_zero_power_w: f64,
    /// The base that divides the checkpointed moment draw: the commanded
    /// draw of a `PowerSetpoint` step, `None` for a schedule-driven step
    /// (the resolved row's un-scale is the reference draw).
    last_nominal_draw_w: Option<f64>,
    last_non_zero_gas_w: f64,
    last_reactive_power_var: f64,
    load_fraction: f64,
    runtime_usage_multiplier: f64,
    mode_override: Option<OperatingMode>,
    power_source_state: ScheduleSourceState,
    gas_source_state: Option<ScheduleSourceState>,
}

/// Deterministic load driven by a time-indexed schedule.
pub struct ScheduledLoad {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    gas_source: Option<ScheduleSource>,
    gains: GainFractions,
    /// Full ZIP model (real + reactive) resolved via
    /// [`crate::config::resolve_zip`]; scheduled loads keep the full
    /// voltage-dependent real-power polynomial (OCHRE parity), so the
    /// resolved regime is governing.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// Per-month scale factors [0..11] applied after load_fraction, e.g. a
    /// ceiling fan off in winter (divergence D-013).
    month_multipliers: Option<[f64; 12]>,
    /// The config's `usage_multiplier` (default 1.0), applied to each
    /// resolved schedule draw in `step()` and reported by the
    /// resolved-parameter read-back.
    usage_multiplier: f64,
    /// Runtime multiplier latched by `ControlSignal::UsageMultiplier`
    /// (default 1.0). Kept separate from the configured `usage_multiplier`
    /// so the resolved-parameter read-back stays immutable.
    runtime_usage_multiplier: f64,
    last_non_zero_power_w: f64,
    last_non_zero_gas_w: f64,
    load_fraction: f64,
    mode_override: Option<OperatingMode>,
    /// Per-step absolute power override set by `PowerSetpoint`. Cleared after each step.
    power_setpoint_override: Option<f64>,
    /// The step's nominal electric draw [W] when a `PowerSetpoint` override
    /// drove it: the override commands real power and the scheduled path does
    /// not scale it by the row (Rule R1 for the override: Q-only, the real
    /// side untouched), so the moment's reference draw is the override
    /// itself. `None` on a schedule-driven step (the resolved row's un-scale
    /// is the reference draw).
    last_nominal_draw_w: Option<f64>,
    power_source: ScheduleSource,
    telemetry_caches: ScheduledLoadTelemetryCaches,
    /// The unavailable-period kinds that zero this load's row, precomputed
    /// from the name and refreshed in `init` and `rename` so a re-init or
    /// rename never steps on a stale mask; see `UnavailablePeriodMask`.
    unavailable_mask: crate::UnavailablePeriodMask,
}

/// Slot caches for the scheduled load's per-step telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct ScheduledLoadTelemetryCaches {
    electric_kw: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    total_sensible_gain_w: TelemetrySlotCache,
    latent_gain_w: TelemetrySlotCache,
    fuel_input_w: TelemetrySlotCache,
}

impl ScheduledLoad {
    #[must_use]
    pub fn new(config: EquipmentConfig, end_use: EndUse, equipment_type: &'static str) -> Self {
        // `init` resolves the zone; until then only an explicit one is known.
        let zone = if end_use == EndUse::EV {
            None
        } else {
            parse_zone_id(&config)
        };
        // The name's mask, before `config.name` moves into the descriptor.
        let unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&config.name);

        let descriptor = EquipmentDescriptor {
            id: EquipmentId(constructor_equipment_id(&config)),
            name: config.name,
            end_use,
            equipment_type: Cow::Borrowed(equipment_type),
            zone,
            fuel: FuelType::Electric,
            stage: ExecutionStage::Independent,
            control_capabilities: ControlCapabilities::LOAD_FRACTION
                | ControlCapabilities::MODE_OVERRIDE
                | ControlCapabilities::POWER_SETPOINT
                | ControlCapabilities::USAGE_MULTIPLIER,
            core_capabilities: CoreCapabilities::ELECTRIC,
            telemetry_fields: scheduled_load_telemetry_fields(),
            zone_type: None,
        };
        let zip = hares_physics::zip::zip_defaults_for_class(equipment_type)
            .unwrap_or_else(hares_physics::zip::ZipLoad::constant_power);
        Self {
            descriptor,
            ports: vec![PortDeclaration::electrical()],
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            gas_source: None,
            gains: GainFractions::default(),
            zip: hares_physics::zip::ResolvedZip::governing(zip),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(zip.pf),
            month_multipliers: None,
            usage_multiplier: 1.0,
            runtime_usage_multiplier: 1.0,
            last_non_zero_power_w: 0.0,
            last_non_zero_gas_w: 0.0,
            load_fraction: 1.0,
            mode_override: None,
            power_setpoint_override: None,
            last_nominal_draw_w: None,
            power_source: ScheduleSource::Constant(0.0),
            telemetry_caches: ScheduledLoadTelemetryCaches::default(),
            unavailable_mask,
        }
    }

    fn update_ports(&mut self) {
        self.ports.clear();
        self.ports.push(PortDeclaration::electrical());
        if let Some(zone) = self.descriptor.zone {
            self.ports.push(PortDeclaration::thermal(zone));
        }
        if self.gas_source.is_some() {
            self.ports.push(PortDeclaration::fuel());
        }
    }

    fn init_from_config(
        &mut self,
        config: &EquipmentConfig,
        env: &EnvironmentState,
    ) -> crate::Result<()> {
        self.power_source = parse_power_schedule_source(config)?;
        self.gas_source = parse_optional_gas_schedule_source(config)?;
        self.gains = GainFractions::from_config(config, &self.descriptor.name)?;
        self.zip = crate::config::resolve_zip(config);
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        crate::config::validate_zip_sums(&self.zip, &self.descriptor.name)?;
        #[cfg(feature = "observe")]
        tracing::debug!(
            equipment_type = %self.descriptor.equipment_type,
            instance = %self.descriptor.name,
            zp = self.zip.zp,
            ip = self.zip.ip,
            pp = self.zip.pp,
            zq = self.zip.zq,
            iq = self.zip.iq,
            pq = self.zip.pq,
            pf = self.zip.pf,
            "resolved ZIP coefficients",
        );
        // A daily profile's own month factors are its shape; the load's month
        // multipliers scale whatever schedule it has on top, the profile
        // included. OCHRE only zeroes a month whose multiplier is 0
        // (divergence D-013).
        self.month_multipliers = parse_month_multipliers(config)?;
        let usage_multiplier = config
            .get_f64(crate::config::KEY_USAGE_MULTIPLIER)
            .unwrap_or(1.0);
        if !usage_multiplier.is_finite() || usage_multiplier < 0.0 {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: config.name.clone(),
                key: crate::config::KEY_USAGE_MULTIPLIER.to_string(),
                reason: format!("must be a finite number not below 0, got {usage_multiplier}"),
            });
        }
        self.usage_multiplier = usage_multiplier;
        self.runtime_usage_multiplier = 1.0;
        self.last_non_zero_power_w = 0.0;
        self.last_non_zero_gas_w = 0.0;
        self.load_fraction = 1.0;
        self.mode_override = None;
        self.power_setpoint_override = None;
        // Update primary fuel type: if a gas schedule exists and the electric
        // schedule is all zeros, this is a gas-only load. Otherwise we keep
        // Electric as the primary fuel (gas consumption is tracked via the Fuel
        // port regardless). Re-init resets the carrier cleanly: a load whose
        // config drops its gas source returns to Electric instead of carrying
        // the prior classification.
        self.descriptor.fuel =
            if self.gas_source.is_some() && is_schedule_source_zero(&self.power_source) {
                FuelType::Gas
            } else {
                FuelType::Electric
            };
        // pf = 0.0 is the "no reactive ZIP configured" sentinel; any nonzero
        // pf (including 1.0, which yields Q = 0 exactly) declares REACTIVE.
        let reactive_supported = self.zip.pf != 0.0;
        self.descriptor.core_capabilities = CoreCapabilities::ELECTRIC
            | if reactive_supported {
                CoreCapabilities::REACTIVE
            } else {
                CoreCapabilities::empty()
            }
            | if self.gas_source.is_some() {
                CoreCapabilities::FUEL
            } else {
                CoreCapabilities::empty()
            };
        self.descriptor.zone = resolve_load_zone(
            config,
            &self.descriptor.end_use,
            self.gains.gives_zone_heat(),
            env,
        )?;
        self.telemetry = default_telemetry();
        self.core_output = CoreOutput::default();
        self.update_ports();
        self.unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&self.descriptor.name);
        Ok(())
    }
}

impl ScheduledLoad {
    /// The expected mean draw before the runtime usage multiplier, which
    /// [`Equipment::expected_mean_power_w`] applies on top.
    fn unscaled_expected_mean_power(&self) -> Option<crate::ExpectedMeanPower> {
        // Gas-only loads draw no real electric power (the electric schedule
        // is all zeros), so their expected electric draw is exactly zero
        // rather than schedule-deferred. A zero configured usage multiplier
        // zeroes every draw for the same reason.
        if self.descriptor.fuel == FuelType::Gas || self.usage_multiplier == 0.0 {
            return Some(crate::ExpectedMeanPower::W(0.0));
        }
        match &self.power_source {
            ScheduleSource::ColumnRef { col_idx, .. } => {
                // `step()` scales every column draw by the usage multiplier
                // and the runtime month multipliers, so the published
                // expectation must carry the same factor. Production column
                // sources carry no runtime multipliers (the resolve layer
                // bakes monthly scaling into the generated column values), so
                // the common case is the usage multiplier alone. With runtime
                // multipliers present: all-zero draws nothing year-round
                // (zero); a uniform finite value scales every month alike and
                // folds into `scale`; anything else (non-uniform or
                // non-finite) is not expressible in `ExpectedMeanPower`, and
                // an unscaled deferral would weight the premise aggregate by a
                // draw the equipment cannot take, so it degrades to `None`.
                match self.month_multipliers {
                    None => Some(crate::ExpectedMeanPower::ScheduleColumn {
                        col_idx: *col_idx,
                        scale: self.usage_multiplier,
                    }),
                    Some(m) => {
                        if m.iter().all(|v| *v == 0.0) {
                            Some(crate::ExpectedMeanPower::W(0.0))
                        } else if m.iter().all(|v| *v == m[0]) {
                            let scale = self.usage_multiplier * m[0];
                            scale
                                .is_finite()
                                .then_some(crate::ExpectedMeanPower::ScheduleColumn {
                                    col_idx: *col_idx,
                                    scale,
                                })
                        } else {
                            None
                        }
                    }
                }
            }
            source => {
                // `step()` scales every draw by the usage multiplier and the
                // runtime month multipliers (`raw * usage_multiplier *
                // load_fraction * month_scale`), so the published expectation
                // must describe the same load: the unscaled source mean would
                // overstate or understate a load's premise weight. Equal-weight
                // month averaging is the same convention `ScheduleSource::mean()`
                // uses for DailyProfile months; a daily profile's own month
                // factors take the multipliers month by month, so the mean is
                // that of their product.
                let mean = match (source, self.month_multipliers) {
                    (
                        ScheduleSource::DailyProfile {
                            weekday,
                            weekend,
                            month_multipliers,
                            max_value,
                        },
                        Some(scale),
                    ) => ScheduleSource::DailyProfile {
                        weekday: *weekday,
                        weekend: *weekend,
                        month_multipliers: std::array::from_fn(|m| month_multipliers[m] * scale[m]),
                        max_value: *max_value,
                    }
                    .mean(),
                    (source, scale) => {
                        source.mean() * scale.map_or(1.0, |m| m.iter().sum::<f64>() / 12.0)
                    }
                };
                let mean = mean * self.usage_multiplier;
                // `ScheduleSource::mean()` has no finiteness guard (it is
                // used for planning hints, not stepping); a non-finite mean
                // must not be published as a weight-looking `Some` value.
                if mean.is_finite() {
                    Some(crate::ExpectedMeanPower::W(mean))
                } else {
                    None
                }
            }
        }
    }
}

impl Equipment for ScheduledLoad {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn schedule_column_indices(&self) -> Vec<usize> {
        crate::schedule_helpers::schedule_source_column_indices(&[
            Some(&self.power_source),
            self.gas_source.as_ref(),
        ])
    }

    fn remap_schedule_columns(
        &mut self,
        remaps: &[hares_types::ScheduleColumnRemap],
    ) -> crate::Result<bool> {
        let mut sources = [Some(&mut self.power_source), self.gas_source.as_mut()];
        Ok(crate::schedule_helpers::remap_schedule_sources(
            &mut sources,
            remaps,
        ))
    }

    fn reset_stochastic_state(&mut self) {
        // The schedule sources at their seeds and cursors: the production
        // phase reads them from the construction position, whatever the
        // warm-up drew.
        self.power_source.reset();
        if let Some(gas) = self.gas_source.as_mut() {
            gas.reset();
        }
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![hares_types::ResolvedParameter::new(
            "usage_multiplier",
            self.usage_multiplier,
            hares_types::Unit::Dimensionless,
        )]
    }

    /// Version 3: the checkpoint carries the latched runtime usage
    /// multiplier beside version 2's moment assembled base.
    fn checkpoint_version() -> u32 {
        3
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn usage_group(&self) -> Option<UsageGroup> {
        if self.descriptor.end_use == EndUse::PLUG_LOADS {
            Some(UsageGroup::PlugLoads)
        } else if self.descriptor.end_use == EndUse::REFRIGERATION
            || self.descriptor.end_use == EndUse::COOKING
            || self.descriptor.end_use == EndUse::LAUNDRY
            || self.descriptor.end_use == EndUse::DISHWASHER
        {
            Some(UsageGroup::Appliances)
        } else {
            None
        }
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
        self.unavailable_mask = crate::UnavailablePeriodMask::for_equipment(&self.descriptor.name);
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, env: &EnvironmentState) -> crate::Result<()> {
        self.init_from_config(config, env)?;
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    fn update_control(&mut self, _env: &EnvironmentState) -> OperatingMode {
        if self.last_non_zero_power_w > 0.0 || self.last_non_zero_gas_w > 0.0 {
            OperatingMode::Standby
        } else {
            OperatingMode::Off
        }
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        _dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        // The step's assembled base: only a PowerSetpoint-driven step has one
        // (set below); every other step's reference draw is the resolved
        // row's un-scale. It commits at the end, so a failed step leaves the
        // checkpointed state unchanged.
        // Grid outage (de-energized bus): all outputs are zero. Gas scheduled
        // loads are also zeroed — modern gas appliances (ranges, dryers,
        // fireplaces with electronic ignition) need electricity to operate.
        // Islanded (battery/generator-backed) homes keep an energized bus and
        // are not affected. See docs/outage-behavior.md.
        let period_zeroed = self.unavailable_mask.is_zeroed(env.unavailable_periods);
        if period_zeroed {
            tracing::debug!(
                load = %self.descriptor.name,
                "the step's unavailable periods zero the load's table row: \
                 the load's outputs are zero for the step"
            );
        }
        if !env.grid.bus_energized(self.electrical_bus_id()) || period_zeroed {
            self.last_non_zero_power_w = 0.0;
            self.last_non_zero_gas_w = 0.0;
            self.last_nominal_draw_w = None;
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.electric_kw,
                tk::ELECTRIC_KW,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.reactive_power_kvar,
                tk::REACTIVE_POWER_KVAR,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.total_sensible_gain_w,
                tk::TOTAL_SENSIBLE_GAIN_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.latent_gain_w,
                tk::LATENT_GAIN_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fuel_input_w,
                tk::FUEL_INPUT_W,
                0.0,
            );
            self.core_output = CoreOutput {
                flows: CoreFlows {
                    electric_w: Some(ElectricPower::Consumption(0.0)),
                    reactive_power_var: self
                        .descriptor
                        .core_capabilities
                        .contains(CoreCapabilities::REACTIVE)
                        .then_some(0.0),
                    fuel_w: self
                        .descriptor
                        .core_capabilities
                        .contains(CoreCapabilities::FUEL)
                        .then_some(FuelPower {
                            fuel_type: FuelType::Gas,
                            consumption_w: 0.0,
                        }),
                    thermal_output_w: None,
                    sensible_cooling_w: None,
                    latent_cooling_w: None,
                },
                state: CoreState {
                    operating_mode: None,
                    soc: None,
                    speed_index: None,
                    setpoint_c: None,
                },
                performance: CorePerformance::default(),
            };
            return Ok(());
        }

        // Mode override Off forces zero output regardless of schedule.
        if self.mode_override == Some(OperatingMode::Off) {
            self.last_non_zero_power_w = 0.0;
            self.last_non_zero_gas_w = 0.0;
            self.last_nominal_draw_w = None;
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.electric_kw,
                tk::ELECTRIC_KW,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.reactive_power_kvar,
                tk::REACTIVE_POWER_KVAR,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.total_sensible_gain_w,
                tk::TOTAL_SENSIBLE_GAIN_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.latent_gain_w,
                tk::LATENT_GAIN_W,
                0.0,
            );
            self.telemetry.set_existing_cached(
                &mut self.telemetry_caches.fuel_input_w,
                tk::FUEL_INPUT_W,
                0.0,
            );
            self.core_output = CoreOutput {
                flows: CoreFlows {
                    electric_w: Some(ElectricPower::Consumption(0.0)),
                    reactive_power_var: self
                        .descriptor
                        .core_capabilities
                        .contains(CoreCapabilities::REACTIVE)
                        .then_some(0.0),
                    fuel_w: self
                        .descriptor
                        .core_capabilities
                        .contains(CoreCapabilities::FUEL)
                        .then_some(FuelPower {
                            fuel_type: FuelType::Gas,
                            consumption_w: 0.0,
                        }),
                    thermal_output_w: None,
                    sensible_cooling_w: None,
                    latent_cooling_w: None,
                },
                state: CoreState {
                    operating_mode: None,
                    soc: None,
                    speed_index: None,
                    setpoint_c: None,
                },
                performance: CorePerformance::default(),
            };
            return Ok(());
        }

        // PowerSetpoint overrides the schedule entirely for this step. The override
        // is cleared at the end of this step (per-step, not persistent).
        let (electric_power_w, reactive_power_var, gas_consumption_w, last_nominal_draw_w) =
            if let Some(override_w) = self.power_setpoint_override.take() {
                // The override commands real power; the reactive side stays
                // the ZIP model's at that power (Rule R1: Q-only, the real
                // side untouched) - an overridden nonzero-pf load keeps its
                // vars, exactly as the scheduled path's Q does. The commanded
                // draw is voltage-invariant, so the moment's reference draw
                // is the override itself: the aggregate divides the step's
                // draw by it and answers the flat response of 1.0 the engine
                // takes, not the resolved row's evaluation.
                let q = self.zip.reactive_var_cached(
                    &self.zip_pf_cache,
                    override_w,
                    env.grid.bus_voltage_pu(self.electrical_bus_id()),
                );
                (override_w, q, 0.0, (override_w > 0.0).then_some(override_w))
            } else {
                // Apply the month multiplier (D-013). Negative schedule
                // values are silently clamped to zero -- OCHRE treats them as "no load" rather
                // than generation; this is intentional for e.g. CSV schedules with placeholder
                // fill values.
                let month_idx = env.civil_time().month0() as usize;
                let month_scale = self.month_multipliers.map(|m| m[month_idx]).unwrap_or(1.0);
                // The schedule is evaluated even when the multiplier is 0:
                // corrupt (non-finite) schedule values must still surface as
                // errors, and a stochastic source's RNG and checkpoint cadence
                // must advance exactly as they do at any multiplier.
                let raw_schedule_w = self.power_source.value_at(env)?;

                let scheduled_power_w = if raw_schedule_w > 0.0 {
                    let base =
                        raw_schedule_w * self.usage_multiplier * self.load_fraction * month_scale;
                    let scaled = if self.runtime_usage_multiplier == 1.0 {
                        base
                    } else {
                        base * self.runtime_usage_multiplier
                    };
                    if !scaled.is_finite() {
                        return Err(HaresError::Simulation(format!(
                            "scheduled load `{}` produced a non-finite electric draw: \
                             schedule {raw_schedule_w} W x usage_multiplier {} x load_fraction \
                             {} x month_scale {month_scale} x runtime_usage_multiplier {}",
                            self.descriptor.name,
                            self.usage_multiplier,
                            self.load_fraction,
                            self.runtime_usage_multiplier,
                        )));
                    }
                    scaled
                } else {
                    0.0
                };

                let gas_schedule_value = if let Some(gas_source) = &mut self.gas_source {
                    gas_source.value_at(env)?
                } else {
                    0.0
                };
                let gas_w = if gas_schedule_value > 0.0 {
                    // OCHRE ScheduledLoad.py:54-55: Load Fraction scales both electric AND gas.
                    let base = gas_schedule_value
                        * self.usage_multiplier
                        * self.load_fraction
                        * month_scale;
                    let scaled = if self.runtime_usage_multiplier == 1.0 {
                        base
                    } else {
                        base * self.runtime_usage_multiplier
                    };
                    if !scaled.is_finite() {
                        return Err(HaresError::Simulation(format!(
                            "scheduled load `{}` produced a non-finite gas draw: \
                             schedule {gas_schedule_value} W x usage_multiplier {} x \
                             load_fraction {} x month_scale {month_scale} x \
                             runtime_usage_multiplier {}",
                            self.descriptor.name,
                            self.usage_multiplier,
                            self.load_fraction,
                            self.runtime_usage_multiplier,
                        )));
                    }
                    scaled
                } else {
                    0.0
                };

                let (real_w, reactive_var) = if scheduled_power_w > 0.0 {
                    // The declared deep-sag response (docs/PHYSICS_DECISIONS.md,
                    // the deep-sag entry): the draw evaluates the row's real
                    // polynomial at the ACTUAL bus voltage through the
                    // recorded deep-sag form (the monotone hold for the
                    // classes whose physics is monotone), and the reactive
                    // side scales with the evaluated real draw.
                    let voltage_pu = env.grid.bus_voltage_pu(self.electrical_bus_id());
                    let real_w = scheduled_power_w * self.zip.deep_sag_real_multiplier(voltage_pu);
                    let reactive_var =
                        self.zip
                            .reactive_var_cached(&self.zip_pf_cache, real_w, voltage_pu);
                    (real_w, reactive_var)
                } else {
                    (0.0, 0.0)
                };
                (real_w, reactive_var, gas_w, None)
            };

        #[cfg(feature = "observe")]
        {
            let tan_phi = self.zip_pf_cache.tan_phi(self.zip.pf);
            tracing::debug!(
                scheduled_load_reactive_var = reactive_power_var,
                scheduled_load_real_w = electric_power_w,
                scheduled_load_pf = self.zip.pf,
                scheduled_load_tan_phi = tan_phi,
                "scheduled load ZIP reactive power diagnostic",
            );
        }

        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: serve the energized fraction and book the
        // remainder as switchover energy (the dead-bus branch above already
        // handled `f == 0`).
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let switchover_unserved_w = availability.unserved(electric_power_w);
        let electric_power_w = availability.served(electric_power_w);
        let reactive_power_var = availability.served(reactive_power_var);
        let gas_consumption_w = availability.served(gas_consumption_w);

        let total_gain_source_w = electric_power_w + gas_consumption_w;
        let Some((gain, total_sensible_w)) = self.gains.checked_of(total_gain_source_w) else {
            return Err(HaresError::Simulation(format!(
                "scheduled load `{}` produced a non-finite thermal gain: \
                 electric {electric_power_w} W + gas {gas_consumption_w} W",
                self.descriptor.name,
            )));
        };
        let latent_gain_w = gain.latent_w;

        if electric_power_w > 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: electric_power_w,
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
            self.last_non_zero_power_w = electric_power_w;
        } else {
            self.last_non_zero_power_w = 0.0;
        }

        if gas_consumption_w > 0.0 {
            ports.accumulate(&PortContribution::Fuel {
                fuel_type: FuelType::Gas,
                consumption_w: gas_consumption_w,
            })?;
            self.last_non_zero_gas_w = gas_consumption_w;
        } else {
            self.last_non_zero_gas_w = 0.0;
        }

        accumulate_zone_gain(ports, self.descriptor.zone, gain)?;
        // The base commits only after the step's fallible work: a failed
        // step leaves the checkpointed state unchanged.
        self.last_nominal_draw_w = last_nominal_draw_w;

        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.total_sensible_gain_w,
            tk::TOTAL_SENSIBLE_GAIN_W,
            total_sensible_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_gain_w,
            tk::LATENT_GAIN_W,
            latent_gain_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.fuel_input_w,
            tk::FUEL_INPUT_W,
            gas_consumption_w,
        );
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_power_w.max(0.0))),
                reactive_power_var: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::REACTIVE)
                    .then_some(reactive_power_var),
                fuel_w: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::FUEL)
                    .then_some(FuelPower {
                        fuel_type: FuelType::Gas,
                        consumption_w: gas_consumption_w.max(0.0),
                    }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }

    fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    fn core_output(&self) -> &CoreOutput {
        &self.core_output
    }

    fn resolved_zip(&self) -> Option<hares_physics::zip::ResolvedZip> {
        Some(self.zip)
    }

    fn nominal_electric_draw_w(&self) -> Option<f64> {
        self.last_nominal_draw_w
    }

    fn expected_mean_power_w(&self) -> Option<crate::ExpectedMeanPower> {
        crate::scale_expected_mean_power(
            self.unscaled_expected_mean_power(),
            self.runtime_usage_multiplier,
        )
    }

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &ScheduledLoadState {
                last_non_zero_power_w: self.last_non_zero_power_w,
                last_nominal_draw_w: self.last_nominal_draw_w,
                last_non_zero_gas_w: self.last_non_zero_gas_w,
                last_reactive_power_var: self.telemetry.get(tk::REACTIVE_POWER_KVAR).unwrap_or(0.0),
                load_fraction: self.load_fraction,
                runtime_usage_multiplier: self.runtime_usage_multiplier,
                mode_override: self.mode_override,
                power_source_state: capture_schedule_source_state(&self.power_source),
                gas_source_state: self.gas_source.as_ref().map(capture_schedule_source_state),
            },
            Self::checkpoint_version(),
            "ScheduledLoad",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::None,
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(
            state,
            "ScheduledLoad",
            self.descriptor().id,
            |snap| {
                snap.extra_none("ScheduledLoad", self.descriptor().id)?;
                self.load_state(&snap.checkpoint)?;
                self.telemetry.clone_from(&snap.telemetry);
                self.core_output.clone_from(&snap.core_output);
                Ok(())
            },
        )
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: ScheduledLoadState = load_versioned(
            state,
            Self::checkpoint_version(),
            "ScheduledLoad",
            self.descriptor().id,
        )?;
        let runtime_usage_multiplier = validate_usage_multiplier(decoded.runtime_usage_multiplier)
            .map_err(|err| {
                HaresError::Equipment(format!(
                    "ScheduledLoad checkpoint has invalid runtime_usage_multiplier: {err}"
                ))
            })?;
        self.last_non_zero_power_w = decoded.last_non_zero_power_w;
        self.last_nominal_draw_w = decoded
            .last_nominal_draw_w
            .filter(|nominal_w| nominal_w.is_finite() && *nominal_w > 0.0);
        self.last_non_zero_gas_w = decoded.last_non_zero_gas_w;
        self.load_fraction = decoded.load_fraction;
        self.runtime_usage_multiplier = runtime_usage_multiplier;
        self.power_setpoint_override = None;
        self.mode_override = decoded.mode_override;
        restore_schedule_source_state(&mut self.power_source, &decoded.power_source_state)?;
        match (&mut self.gas_source, decoded.gas_source_state.as_ref()) {
            (Some(source), Some(saved)) => restore_schedule_source_state(source, saved)?,
            (None, Some(_)) => {
                return Err(HaresError::Equipment(
                    "checkpoint has gas schedule state but equipment has no gas schedule source"
                        .to_string(),
                ));
            }
            (Some(source), None) => match source {
                ScheduleSource::Constant(_)
                | ScheduleSource::DailyProfile { .. }
                | ScheduleSource::ColumnRef { .. }
                | ScheduleSource::SolarAware { .. }
                | ScheduleSource::TimeWindows { .. } => {}
                _ => {
                    return Err(HaresError::Equipment(
                            "checkpoint is missing gas schedule state for a stateful gas schedule source".to_string(),
                        ));
                }
            },
            (None, None) => {}
        }
        self.telemetry
            .insert(tk::ELECTRIC_KW, self.last_non_zero_power_w);
        self.telemetry
            .insert(tk::REACTIVE_POWER_KVAR, decoded.last_reactive_power_var);
        // last_non_zero_power_w already holds the ZIP-adjusted kW value (set in step()),
        // so the thermal gain reconstruction below is accurate -- it does not need a
        // separate voltage correction. The same ZIP-adjusted wattage drives sensible/latent
        // heat gains regardless of what the voltage was at the time of last non-zero output.
        let total_gain_source_w = (self.last_non_zero_power_w) + self.last_non_zero_gas_w;
        self.telemetry.insert(
            tk::TOTAL_SENSIBLE_GAIN_W,
            total_gain_source_w * self.gains.sensible,
        );
        self.telemetry
            .insert(tk::LATENT_GAIN_W, total_gain_source_w * self.gains.latent);
        self.telemetry
            .insert(tk::FUEL_INPUT_W, self.last_non_zero_gas_w);
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(
                    self.last_non_zero_power_w.max(0.0),
                )),
                reactive_power_var: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::REACTIVE)
                    .then_some(decoded.last_reactive_power_var),
                fuel_w: self
                    .descriptor
                    .core_capabilities
                    .contains(CoreCapabilities::FUEL)
                    .then_some(FuelPower {
                        fuel_type: FuelType::Gas,
                        consumption_w: self.last_non_zero_gas_w.max(0.0),
                    }),
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: None,
            },
            state: CoreState {
                operating_mode: None,
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        Ok(())
    }

    fn apply_signal(&mut self, signal: &ControlSignal) -> crate::Result<()> {
        match signal {
            ControlSignal::LoadFraction { fraction } => {
                self.load_fraction = fraction.max(0.0);
                Ok(())
            }
            ControlSignal::UsageMultiplier { multiplier } => {
                self.runtime_usage_multiplier = validate_usage_multiplier(*multiplier)?;
                Ok(())
            }
            ControlSignal::ModeOverride { mode } => {
                self.mode_override = Some(*mode);
                Ok(())
            }
            ControlSignal::ModeOverrideRelease => {
                self.mode_override = None;
                Ok(())
            }
            ControlSignal::PowerSetpoint { active_power_w, .. } => {
                if !active_power_w.is_finite() {
                    return Err(HaresError::Control(
                        "ScheduledLoad PowerSetpoint active_power_w must be finite".to_string(),
                    ));
                }
                self.power_setpoint_override = Some(active_power_w.max(0.0));
                Ok(())
            }
            _ => Err(HaresError::Control(format!(
                "ScheduledLoad does not accept control signal: {signal:?}"
            ))),
        }
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    for (class, end_use) in CLASSES {
        registry.register(
            *class,
            Box::new(move |config| Box::new(ScheduledLoad::new(config, end_use.clone(), class))),
        );
    }
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(5);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::TOTAL_SENSIBLE_GAIN_W, 0.0);
    telemetry.insert(tk::LATENT_GAIN_W, 0.0);
    telemetry.insert(tk::FUEL_INPUT_W, 0.0);
    telemetry
}

fn scheduled_load_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ELECTRIC_KW, "ZIP-adjusted active electrical power draw"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "ZIP-adjusted reactive electrical power",
        ),
        TelemetryField::power_w(
            tk::TOTAL_SENSIBLE_GAIN_W,
            "Total sensible thermal gain (convective + radiant) to assigned zone",
        ),
        TelemetryField::power_w(tk::LATENT_GAIN_W, "Latent thermal gain to assigned zone"),
        TelemetryField::power_w(
            tk::FUEL_INPUT_W,
            "Gas fuel consumption rate converted to watts",
        ),
    ]
}

fn parse_power_schedule_source(config: &EquipmentConfig) -> crate::Result<ScheduleSource> {
    let source = config
        .get_str(KEY_POWER_SCHEDULE_SOURCE)
        .ok_or_else(|| {
            HaresError::Equipment(format!(
                "missing required key `{KEY_POWER_SCHEDULE_SOURCE}`"
            ))
        })?
        .to_ascii_lowercase();

    match source.as_str() {
        "column" => {
            let Some(col_idx) = parse_usize(config, KEY_POWER_SCHEDULE_COL)? else {
                return Err(HaresError::Equipment(format!(
                    "missing required key `{KEY_POWER_SCHEDULE_COL}` for column power schedule"
                )));
            };
            Ok(ScheduleSource::ColumnRef {
                col_idx,
                boundary: BoundaryPolicy::Error,
            })
        }
        "daily_profile" => {
            // The raw key enters in W (SI); the source holds W (SI).
            let max_value = config
                .get_f64(KEY_POWER_PROFILE_MAX_W)
                .ok_or_else(|| {
                HaresError::Equipment(format!(
                    "missing required key `{KEY_POWER_PROFILE_MAX_W}` for daily_profile power schedule"
                ))
            })?;
            let weekday = config
                .get_f64_array(KEY_POWER_PROFILE_WEEKDAY)
                .map(slice_to_24)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "missing required key `{KEY_POWER_PROFILE_WEEKDAY}` for daily_profile power schedule"
                    ))
                })?;
            let weekend = config
                .get_f64_array(KEY_POWER_PROFILE_WEEKEND)
                .map(slice_to_24)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "missing required key `{KEY_POWER_PROFILE_WEEKEND}` for daily_profile power schedule"
                    ))
                })?;
            let month_multipliers = config
                .get_f64_array(KEY_POWER_PROFILE_MONTH)
                .map(slice_to_12)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "missing required key `{KEY_POWER_PROFILE_MONTH}` for daily_profile power schedule"
                    ))
                })?;
            Ok(ScheduleSource::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            })
        }
        "constant" => {
            // The raw key enters in W (SI); the source holds W (SI).
            let Some(v) = config.get_f64(KEY_POWER_CONSTANT_W) else {
                return Err(HaresError::Equipment(format!(
                    "missing required key `{KEY_POWER_CONSTANT_W}` for constant power schedule"
                )));
            };
            Ok(ScheduleSource::Constant(v))
        }
        _ => Err(HaresError::Equipment(format!(
            "unsupported {KEY_POWER_SCHEDULE_SOURCE} value `{source}` (expected `column`, `daily_profile`, or `constant`)"
        ))),
    }
}

fn parse_optional_gas_schedule_source(
    config: &EquipmentConfig,
) -> crate::Result<Option<ScheduleSource>> {
    let Some(source) = config.get_str(KEY_GAS_SCHEDULE_SOURCE) else {
        return Ok(None);
    };
    let source = source.to_ascii_lowercase();
    let gas_source = match source.as_str() {
        "column" => {
            let Some(col_idx) = parse_usize(config, KEY_GAS_SCHEDULE_COL)? else {
                return Err(HaresError::Equipment(format!(
                    "missing required key `{KEY_GAS_SCHEDULE_COL}` for column gas schedule"
                )));
            };
            ScheduleSource::ColumnRef {
                col_idx,
                boundary: BoundaryPolicy::Error,
            }
        }
        "daily_profile" => {
            let max_value = config.get_f64(KEY_GAS_PROFILE_MAX).ok_or_else(|| {
                HaresError::Equipment(format!(
                    "missing required key `{KEY_GAS_PROFILE_MAX}` for daily_profile gas schedule"
                ))
            })?;
            let weekday = config
                .get_f64_array(KEY_GAS_PROFILE_WEEKDAY)
                .map(slice_to_24)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "missing required key `{KEY_GAS_PROFILE_WEEKDAY}` for daily_profile gas schedule"
                    ))
                })?;
            let weekend = config
                .get_f64_array(KEY_GAS_PROFILE_WEEKEND)
                .map(slice_to_24)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "missing required key `{KEY_GAS_PROFILE_WEEKEND}` for daily_profile gas schedule"
                    ))
                })?;
            let month_multipliers = config
                .get_f64_array(KEY_GAS_PROFILE_MONTH)
                .map(slice_to_12)
                .ok_or_else(|| {
                    HaresError::Equipment(format!(
                        "missing required key `{KEY_GAS_PROFILE_MONTH}` for daily_profile gas schedule"
                    ))
                })?;
            ScheduleSource::DailyProfile {
                weekday,
                weekend,
                month_multipliers,
                max_value,
            }
        }
        "constant" => {
            let Some(v) = config.get_f64(KEY_GAS_CONSTANT) else {
                return Err(HaresError::Equipment(format!(
                    "missing required key `{KEY_GAS_CONSTANT}` for constant gas schedule"
                )));
            };
            ScheduleSource::Constant(v)
        }
        _ => {
            return Err(HaresError::Equipment(format!(
                "unsupported {KEY_GAS_SCHEDULE_SOURCE} value `{source}`"
            )));
        }
    };
    Ok(Some(gas_source))
}

fn is_schedule_source_zero(source: &ScheduleSource) -> bool {
    match source {
        ScheduleSource::Constant(v) => *v == 0.0,
        ScheduleSource::DailyProfile { max_value, .. } => *max_value == 0.0,
        ScheduleSource::Shared { data, .. } => data.iter().all(|v| *v == 0.0),
        ScheduleSource::ColumnRef { .. }
        | ScheduleSource::SolarAware { .. }
        | ScheduleSource::Stochastic { .. }
        | ScheduleSource::TimeWindows { .. } => false,
        // Wildcard required: ScheduleSource is #[non_exhaustive].
        // New variants must be handled explicitly here.
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_types::{
        BoundaryPolicy, ControlSignal, DomainUpdate, EnvironmentState, FuelType, GridState,
        PortSlots, SCHEDULE_DOMAIN_ID, ScheduleSource, TelemetryField, WeatherState, ZoneId,
        ZoneMap, ZoneState,
    };
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    use hares_types::telemetry_keys as tk;

    use hares_physics::zip::{ResolvedZip, ZipLoad};

    use super::{
        KEY_GAS_CONSTANT, KEY_GAS_SCHEDULE_SOURCE, KEY_POWER_CONSTANT_W, KEY_POWER_SCHEDULE_COL,
        KEY_POWER_SCHEDULE_SOURCE, ScheduledLoad,
    };
    use crate::gain_fractions::{
        KEY_LATENT as KEY_LATENT_GAIN_FRACTION, KEY_RADIANT as KEY_RADIATIVE_GAIN_FRACTION,
        KEY_SENSIBLE as KEY_SENSIBLE_GAIN_FRACTION,
    };

    use crate::schedule_helpers::KEY_MONTH_MULTIPLIER_PREFIX;
    use crate::{Equipment, EquipmentConfig, EquipmentRegistry};

    fn base_env() -> EnvironmentState {
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c: 21.0,
                humidity_ratio: 0.008,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 12.0,
                sky_temp_c: 7.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![],
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                ..Default::default()
            },
            grid: GridState {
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
            equipment_telemetry: std::collections::HashMap::new(),
            equipment_core: std::collections::HashMap::new(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .expect("UTC offset")
                .with_ymd_and_hms(2026, 3, 18, 0, 0, 0)
                .single()
                .expect("valid UTC timestamp"),
            time_res: ChronoDuration::minutes(15),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config_with_schedule(name: &str, ochre_class: &str, schedule: &[f64]) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
        // The tests' schedule values are the kW working values they
        // reason in; the raw key enters in W.
        raw.insert(
            KEY_POWER_CONSTANT_W.to_string(),
            (schedule.first().copied().unwrap_or(0.0) * 1000.0).into(),
        );
        raw.insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        EquipmentConfig::raw(name.to_string(), ochre_class.to_string(), raw)
    }

    fn config_with_extras(
        name: &str,
        ochre_class: &str,
        schedule: &[f64],
        extras: &[(&str, crate::config::ConfigValue)],
    ) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
        // The tests' schedule values are the kW working values they
        // reason in; the raw key enters in W.
        raw.insert(
            KEY_POWER_CONSTANT_W.to_string(),
            (schedule.first().copied().unwrap_or(0.0) * 1000.0).into(),
        );
        for (k, v) in extras {
            raw.insert(k.to_string(), v.clone());
        }
        EquipmentConfig::raw(name.to_string(), ochre_class.to_string(), raw)
    }

    fn config_no_zone(name: &str, ochre_class: &str, schedule: &[f64]) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
        // The tests' schedule values are the kW working values they
        // reason in; the raw key enters in W.
        raw.insert(
            KEY_POWER_CONSTANT_W.to_string(),
            (schedule.first().copied().unwrap_or(0.0) * 1000.0).into(),
        );
        EquipmentConfig::raw(name.to_string(), ochre_class.to_string(), raw)
    }

    /// A ZIP sidecar with the given real-power polynomial, no reactive
    /// component (pf = 0 sentinel), and unity reactive base.
    fn real_only_zip(zp: f64, ip: f64, pp: f64) -> ZipLoad {
        ZipLoad {
            zp,
            ip,
            pp,
            ..ZipLoad::constant_power()
        }
    }

    #[test]
    fn init_rejects_invalid_zip_sum() {
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(real_only_zip(0.2, 0.2, 0.2)); // sum = 0.6
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(err.to_string().contains("invalid ZIP coefficients"));
    }

    #[test]
    fn zip_voltage_uses_env_grid_voltage() {
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[2.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(real_only_zip(0.2, 0.3, 0.5));
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        env.grid.voltage_pu = 0.95;
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let expected_multiplier = 0.2 * 0.95 * 0.95 + 0.3 * 0.95 + 0.5;
        let expected_w = 2000.0 * expected_multiplier;
        assert!((ports.electrical.net_active_w() - expected_w).abs() < 1.0);
    }

    #[test]
    fn thermal_gains_follow_config_fractions() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.5.into()),
                (KEY_LATENT_GAIN_FRACTION, 0.2.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.thermal[0].sensible_gain_w - 500.0).abs() < 1e-12);
        assert!((ports.thermal[0].latent_gain_w - 200.0).abs() < 1e-12);
    }

    #[test]
    fn missing_sensible_gain_fraction_returns_err_on_init() {
        // Construct a config without any sensible_gain_fraction key.
        let mut raw: std::collections::HashMap<String, crate::config::ConfigValue> =
            std::collections::HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
        raw.insert(KEY_POWER_CONSTANT_W.to_string(), 1000.0.into());
        // NOTE: KEY_SENSIBLE_GAIN_FRACTION deliberately omitted.
        let config = crate::EquipmentConfig::raw("s".to_string(), "Lighting".to_string(), raw);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("sensible_gain_fraction missing"),
            "expected 'sensible_gain_fraction missing' error, got: {err}"
        );
    }

    #[test]
    fn out_of_range_sensible_gain_fraction_returns_err() {
        use crate::config::ConfigValue;
        let mut raw: std::collections::HashMap<String, ConfigValue> =
            std::collections::HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
        raw.insert(KEY_POWER_CONSTANT_W.to_string(), 1000.0.into());
        raw.insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 1.5.into());

        let config = crate::EquipmentConfig::raw("s".to_string(), "Lighting".to_string(), raw);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        let result = eq.init(&config, &env);
        assert!(
            result.is_err(),
            "init() must return Err for sensible_gain_fraction=1.5 outside [0.0, 1.0]; \
             got Ok (upper-bound validation missing)"
        );
    }

    #[test]
    fn lighting_physics_uses_point_seven_sensible_fraction() {
        let config = config_with_extras(
            "s",
            "Indoor Lighting",
            &[1.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.70.into())],
        );
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Indoor Lighting",
        );
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.thermal[0].sensible_gain_w - 700.0).abs() < 1e-12);
    }

    #[test]
    fn zero_or_negative_schedule_value_writes_no_power() {
        let config = config_with_schedule("s", "Lighting", &[0.0, -2.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);

        env.current_time += ChronoDuration::minutes(15);
        ports.zero();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
    }

    #[test]
    fn load_fraction_rejects_out_of_domain_on_unchecked_path() {
        // The arm clamps only at zero (`fraction.max(0.0)`): a fraction
        // above 1 is stored raw and multiplies the schedule power directly
        // (5.0 → five times the load), while a negative or NaN fraction is
        // silently resolved to 0.0 (f64::max ignores NaN) — a load that
        // quietly turns off. The central validator rejects all of these on
        // the checked path; the arm must not silently rewrite them.
        let config = config_with_schedule("s", "Lighting", &[3.0, 3.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        for bad in [5.0, -0.5, f64::NAN] {
            let err = eq
                .apply_control_unchecked(&ControlSignal::LoadFraction { fraction: bad })
                .expect_err("out-of-domain LoadFraction must be rejected");
            assert!(
                format!("{err:?}").to_lowercase().contains("fraction"),
                "error must name the signal for {bad}, got {err:?}"
            );
        }
    }

    #[test]
    fn power_setpoint_overrides_schedule_for_one_step() {
        // Schedule produces 3.0 kW; PowerSetpoint should override it with 5.0 kW for one step,
        // then revert to the schedule on the next step.
        let config = config_with_schedule("s", "Lighting", &[3.0, 3.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            (ports.electrical.net_active_w() - 5000.0).abs() < 10.0,
            "step 1 should use setpoint 5.0"
        );

        // No new PowerSetpoint issued -- next step reverts to schedule value.
        env.current_time += ChronoDuration::minutes(15);
        ports.zero();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            (ports.electrical.net_active_w() - 3000.0).abs() < 10.0,
            "step 2 should revert to schedule 3.0"
        );
    }

    /// A `PowerSetpoint` moment is voltage-invariant: the override commands
    /// real power and the scheduled path does not scale it by the row (Rule
    /// R1 for the override: Q-only, the real side untouched), so the engine
    /// answers a response of exactly 1.0 at every voltage. The assembled
    /// normalization must divide the draw by itself; with no base, the
    /// aggregate un-scales through the Lighting row and publishes 0.345 at
    /// 0.5 pu for a draw the row never scaled.
    #[test]
    fn a_power_setpoint_moment_reports_its_flat_response_as_the_base() {
        let run = |voltage_pu: f64| -> ScheduledLoad {
            let config = config_with_schedule("s", "Lighting", &[3.0]);
            let mut env = base_env();
            env.grid.voltage_pu = voltage_pu;
            let mut eq =
                ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
            eq.init(&config, &env).unwrap();
            eq.apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 400.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
            let mut ports = PortSlots {
                thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            eq
        };
        let draw = |eq: &ScheduledLoad| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the load must report its draw, got {other:?}"),
        };

        let nominal_unit = run(1.0);
        let sag_unit = run(0.5);
        // The commanded draw is the same at both voltages (the override is
        // not row-scaled), and the fixture discriminates: the row's own
        // evaluation at 0.5 pu is 0.345.
        assert_eq!(draw(&nominal_unit), 400.0, "fixture: the override draws");
        assert_eq!(draw(&sag_unit), 400.0, "fixture: the override is flat");
        let row = sag_unit.resolved_zip().expect("governing row");
        assert!(
            (row.deep_sag_real_multiplier(0.5) - 0.345).abs() < 1e-12,
            "fixture: the Lighting row must evaluate 0.345 at 0.5 pu"
        );

        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("an overridden step knows its reference draw");
        assert_eq!(
            reported_nominal, 400.0,
            "the base of a flat override moment is the commanded draw"
        );
        let response = draw(&sag_unit) / reported_nominal;
        assert!(
            (response - 1.0).abs() < 1e-15,
            "the assembled response of a flat override is exactly 1.0, got \
             {response} (the row's un-scale would answer 0.345)"
        );
    }

    /// The flat overridden moment's base is checkpoint state: the checkpoint
    /// publishes the commanded draw, so the base that divides it must
    /// travel in the same blob. Without it the restored read un-scales a
    /// flat draw through the Lighting row (0.345 at 0.5 pu, a response the
    /// store never takes).
    #[test]
    fn checkpoint_restores_a_flat_overrides_base_with_its_draw() {
        let run = |override_w: Option<f64>| -> ScheduledLoad {
            let config = config_with_schedule("s", "Lighting", &[3.0]);
            let mut env = base_env();
            env.grid.voltage_pu = 0.5;
            let mut eq =
                ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
            eq.init(&config, &env).unwrap();
            if let Some(active_power_w) = override_w {
                eq.apply_control(&ControlSignal::PowerSetpoint {
                    active_power_w,
                    reactive_power_var: None,
                    min_soc: None,
                    max_soc: None,
                })
                .unwrap();
            }
            let mut ports = PortSlots {
                thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            eq
        };

        let overridden = run(Some(400.0));
        let base = overridden
            .nominal_electric_draw_w()
            .expect("an overridden step knows its reference draw");
        let blob = overridden.save_state().expect("checkpoint");

        // A fresh instance restores the base with the draw the blob
        // carries.
        let mut fresh = run(None);
        assert_eq!(
            fresh.nominal_electric_draw_w(),
            None,
            "fixture: a schedule-only step has no assembled base"
        );
        fresh.load_state(&blob).unwrap();
        assert_eq!(
            fresh.nominal_electric_draw_w(),
            Some(base),
            "the checkpoint publishes the moment's draw, so it must restore \
             the base that divides it"
        );

        // A used instance's pre-restore base is not the checkpoint's: the
        // restore replaces it, never keeps it.
        let mut used = run(Some(300.0));
        assert_eq!(
            used.nominal_electric_draw_w(),
            Some(300.0),
            "fixture: the pre-restore override is a different base"
        );
        used.load_state(&blob).unwrap();
        assert_eq!(
            used.nominal_electric_draw_w(),
            Some(base),
            "a restore replaces the base: the checkpoint's flat draw divides \
             by the commanded draw, never by the pre-restore override"
        );
    }

    fn telemetry_bits(telemetry: &hares_types::Telemetry) -> std::collections::BTreeMap<&str, u64> {
        telemetry
            .iter()
            .map(|(key, value)| (key, value.to_bits()))
            .collect()
    }

    /// A checkpoint restore onto an instance whose slot caches were warmed
    /// against the pre-restore run must leave the next step publishing exactly
    /// what a cold-cache instance restored from the same blob publishes. The
    /// restore keeps the key set, so the warm caches stay valid and the two
    /// must agree bit for bit.
    #[test]
    fn restore_then_step_matches_a_cold_cache_restore() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.5],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.5.into())],
        );
        let env = base_env();
        let ports_for = || PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let build = || {
            let mut load =
                ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
            load.init(&config, &env).unwrap();
            load
        };

        let mut source = build();
        for _ in 0..3 {
            let mut ports = ports_for();
            source
                .step(&env, Duration::from_secs(900), &mut ports)
                .unwrap();
        }
        let state = source.save_state().unwrap();

        // The target steps before the restore, warming its slot caches.
        let mut target = build();
        {
            let mut ports = ports_for();
            target
                .step(&env, Duration::from_secs(900), &mut ports)
                .unwrap();
        }
        target.load_state(&state).unwrap();

        // The reference is restored into a cold-cache instance.
        let mut reference = build();
        reference.load_state(&state).unwrap();

        for load in [&mut target, &mut reference] {
            let mut ports = ports_for();
            load.step(&env, Duration::from_secs(900), &mut ports)
                .unwrap();
        }

        assert!(
            reference
                .telemetry()
                .get(tk::ELECTRIC_KW)
                .is_some_and(|p| p > 0.0),
            "fixture: the restored step must publish a positive electric draw"
        );
        assert_eq!(
            telemetry_bits(target.telemetry()),
            telemetry_bits(reference.telemetry()),
            "a warm-cache instance restored from a blob must step to exactly a \
             cold-cache instance restored from the same blob"
        );
    }

    /// A `PowerSetpoint` override keeps the load's reactive power: Q comes
    /// from the ZIP model at the commanded real power, exactly as the
    /// scheduled path's Q does. The pre-fix override returned
    /// `(override_w, 0.0, 0.0)`, so a nonzero-pf load overriding its power
    /// for a step reported P with no Q - the reactive power of the load
    /// vanished for the step.
    #[test]
    fn power_setpoint_override_keeps_reactive_power_from_the_zip_model() {
        let mut config = config_with_schedule("s", "Lighting", &[3.0]);
        // A nonzero-pf ZIP: pf = 0.9, unity reactive base (constant-power
        // reactive: zq = iq = 0, pq = 1).
        let mut zip = ZipLoad::constant_power();
        zip.pf = 0.9;
        config.zip = Some(zip);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 5000.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let q = ports.electrical.reactive_power_var;
        let expected = 5000.0 * 0.9_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-6,
            "an overridden setpoint must keep the ZIP model's reactive power \
             (expected ~{expected} var at pf 0.9), got {q} var"
        );
    }

    #[test]
    fn unsupported_control_signal_is_rejected() {
        let config = config_with_schedule("s", "Lighting", &[1.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        eq.init(&config, &base_env()).unwrap();
        let err = eq
            .apply_control(&ControlSignal::SOCTarget {
                target_soc: 0.8,
                min_soc: None,
                max_soc: None,
            })
            .unwrap_err();
        assert!(err.to_string().contains("unsupported control signal"));
    }

    #[test]
    fn load_fraction_scales_electric_output() {
        let config = config_with_schedule("s", "Lighting", &[2.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.electrical.net_active_w() - 1000.0).abs() < 10.0);
    }

    #[test]
    fn mode_override_off_forces_zero_power() {
        let config = config_with_schedule("s", "Lighting", &[5.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
    }

    /// A DR event's turn-off releases at the event's end: the mode release
    /// hands the load back to its schedule.
    #[test]
    fn mode_release_returns_the_load_to_its_schedule() {
        let config = config_with_schedule("s", "Lighting", &[5.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: hares_types::OperatingMode::Off,
        })
        .unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);

        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            (ports.electrical.net_active_w() - 5000.0).abs() < 10.0,
            "the released load must follow its schedule again"
        );
    }

    #[test]
    fn voltage_outage_forces_zero_output() {
        let config = config_with_schedule("s", "Lighting", &[3.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();
        env.grid.voltage_pu = 0.0;

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.thermal[0].sensible_gain_w, 0.0);
    }

    /// The unavailable-period gating follows the instance's name across a
    /// rename: the mask precomputes the rows the name answers, so a rename
    /// from a gated class to an ungated name (and into a multi-instance
    /// spelling) changes exactly which flagged periods zero the step.
    #[test]
    fn rename_updates_the_unavailable_period_gating() {
        // The gating follows the instance name, so the fixture's name must
        // be the gated class itself (existing tests name their loads "s",
        // which answers no row and so never gates).
        let config = config_with_schedule("Lighting", "Lighting", &[3.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        // "Lighting" answers a Vacancy-or-Outage row; flag only the Vacancy
        // kind so the gated and ungated steps differ through it alone.
        env.unavailable_periods.vacancy = true;
        eq.init(&config, &env).unwrap();
        // A fresh port buffer per step: the gated branch returns early
        // without an electrical contribution, so a reused buffer would read
        // the previous step's stale draw.
        let step_draw = |eq: &mut ScheduledLoad| {
            let mut ports = PortSlots {
                thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
                ..PortSlots::default()
            };
            eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
            ports.electrical.net_active_w()
        };

        assert_eq!(
            step_draw(&mut eq),
            0.0,
            "the Vacancy period zeroes the Lighting row"
        );

        // Renamed to a class that answers no row: the same flagged step runs.
        eq.rename("Microwave".to_string());
        let draw = step_draw(&mut eq);
        assert!(
            (draw - 3_000.0).abs() < 10.0,
            "a name answering no row keeps the load running, got {draw}"
        );

        // Renamed into the "Class #2" spelling of a gated class: gated again.
        eq.rename("Clothes Washer #2".to_string());
        assert_eq!(
            step_draw(&mut eq),
            0.0,
            "the multi-instance spelling resolves to its class's gated row"
        );
    }

    /// An islanded home (utility out, backup source holding the bus at
    /// nominal) keeps its scheduled loads running at nominal power.
    #[test]
    fn islanded_home_keeps_scheduled_load_running() {
        let config = config_with_schedule("s", "Lighting", &[3.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();
        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = Some(1.0);

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            (ports.electrical.net_active_w() - 3_000.0).abs() < 10.0,
            "islanded bus at nominal voltage powers the load at schedule power, got {}",
            ports.electrical.net_active_w()
        );
    }

    #[test]
    fn load_fraction_state_round_trip() {
        let config = config_with_schedule("s", "Lighting", &[2.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.7 })
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        restored.init(&config, &env).unwrap();
        restored.load_state(&state).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        restored
            .step(&env, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!((ports.electrical.net_active_w() - 1400.0).abs() < 10.0);
    }

    #[test]
    fn gas_schedule_writes_fuel_contribution() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 1000.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.fuel.get(FuelType::Gas), 1000.0);
        assert!(ports.electrical.net_active_w() > 0.0);
    }

    #[test]
    fn gas_schedule_in_watts_is_supported() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 1000.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.fuel.get(FuelType::Gas), 1000.0);
    }

    #[test]
    fn stepping_past_schedule_end_returns_error() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();
        eq.power_source = ScheduleSource::Shared {
            data: Arc::from(vec![1.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        };
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        env.current_time += ChronoDuration::minutes(15);
        ports.zero();
        let err = eq
            .step(&env, Duration::from_secs(900), &mut ports)
            .unwrap_err();
        assert!(err.to_string().contains("out of bounds"));
    }

    #[test]
    fn state_round_trip_preserves_source_state_and_last_values() {
        let config = config_with_schedule("s", "Lighting", &[1.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();
        eq.power_source = ScheduleSource::Shared {
            data: Arc::from(vec![1.0, 2.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        };
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        env.current_time += ChronoDuration::minutes(15);
        ports.zero();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let state = eq.save_state().unwrap();

        let mut restored =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        restored.init(&config, &base_env()).unwrap();
        restored.power_source = ScheduleSource::Shared {
            data: Arc::from(vec![1.0, 2.0]),
            cursor: 0,
            boundary: BoundaryPolicy::Error,
        };
        restored.load_state(&state).unwrap();
        let telemetry = restored.telemetry();
        assert_eq!(telemetry.get(tk::ELECTRIC_KW), Some(2.0));
    }

    #[test]
    fn column_ref_reads_from_schedule_custom_domain() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[0.0],
            &[
                (KEY_POWER_SCHEDULE_SOURCE, "column".into()),
                (KEY_POWER_SCHEDULE_COL, 1.0.into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
            ],
        );

        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![],
            // The schedule columns are W (SI): 2.5 kW, 7.25 kW.
            custom_payload: Some(vec![2500.0, 7250.0]),
            interzone_exchanges: Vec::new(),
        });
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        // The schedule domain's column values are W: 7.25 kW = 7250 W.
        assert!((ports.electrical.net_active_w() - 7250.0).abs() < 10.0);
    }

    #[test]
    fn stochastic_source_is_deterministic_across_save_restore() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[0.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        let mut env = base_env();
        let mut a = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        a.init(&config, &env).unwrap();
        a.power_source = ScheduleSource::Stochastic {
            kind: hares_types::DistributionKind::Gaussian {
                mean: 1.0,
                std_dev: 0.2,
            },
            seed: [9_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([9_u8; 32]),
            clamp_min: None,
            clamp_max: None,
        };

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        a.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        env.current_time += ChronoDuration::minutes(15);
        ports.zero();
        a.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let checkpoint = a.save_state().unwrap();

        let mut b = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        b.init(&config, &env).unwrap();
        b.power_source = ScheduleSource::Stochastic {
            kind: hares_types::DistributionKind::Gaussian {
                mean: 1.0,
                std_dev: 0.2,
            },
            seed: [9_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([9_u8; 32]),
            clamp_min: None,
            clamp_max: None,
        };
        b.load_state(&checkpoint).unwrap();

        let mut ports_a = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let mut ports_b = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        for _ in 0..4 {
            env.current_time += ChronoDuration::minutes(15);
            ports_a.zero();
            ports_b.zero();
            a.step(&env, Duration::from_secs(900), &mut ports_a)
                .unwrap();
            b.step(&env, Duration::from_secs(900), &mut ports_b)
                .unwrap();
            assert!(
                (ports_a.electrical.net_active_w() - ports_b.electrical.net_active_w()).abs()
                    < 1e-12
            );
        }
    }

    /// An initialized load at the given usage multiplier whose configured
    /// constant is zero, so only a caller-installed power source contributes.
    fn load_at_multiplier(usage_multiplier: f64) -> ScheduledLoad {
        let config = config_with_extras(
            "scaled",
            "Lighting",
            &[0.0],
            &[
                (crate::config::KEY_USAGE_MULTIPLIER, usage_multiplier.into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        eq.init(&config, &base_env()).expect("init");
        eq
    }

    /// Step one 900 s interval and return the electric draw [W].
    fn step_w(eq: &mut ScheduledLoad, env: &EnvironmentState) -> f64 {
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(env, Duration::from_secs(900), &mut ports)
            .expect("step");
        ports.electrical.net_active_w()
    }

    /// The usage multiplier scales the draw of every `ScheduleSource`
    /// variant by one linear factor applied in `step()`. The old path
    /// mutated the source at init, which silently skipped `ColumnRef` and
    /// `SolarAware`, cloned `Shared`, and warned without scaling `LogNormal`
    /// and `Bernoulli`; scaling the resolved value covers all seven
    /// uniformly.
    #[test]
    fn usage_multiplier_scales_every_schedule_source_variant() {
        let mut env = base_env();
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![],
            // The schedule column is W (SI): 1000 W.
            custom_payload: Some(vec![1000.0]),
            interzone_exchanges: Vec::new(),
        });

        let window = hares_types::TimeWindow::new(hares_types::DayFilter::Any, 0, 1440, 1000.0);
        let variants: Vec<(&str, ScheduleSource)> = vec![
            ("Constant", ScheduleSource::Constant(1000.0)),
            (
                "DailyProfile",
                ScheduleSource::DailyProfile {
                    weekday: [1.0; 24],
                    weekend: [1.0; 24],
                    month_multipliers: [1.0; 12],
                    max_value: 1000.0,
                },
            ),
            (
                "ColumnRef",
                ScheduleSource::ColumnRef {
                    col_idx: 0,
                    boundary: BoundaryPolicy::Error,
                },
            ),
            (
                "SolarAware",
                ScheduleSource::SolarAware {
                    daytime_fraction: 1.0,
                    evening_fraction: 1.0,
                    overnight_fraction: 1.0,
                    month_multipliers: [1.0; 12],
                    max_value: 1000.0,
                    dusk_altitude_threshold_deg: 0.0,
                    dawn_altitude_threshold_deg: -6.0,
                },
            ),
            (
                "Shared",
                ScheduleSource::Shared {
                    data: Arc::from(vec![1000.0]),
                    cursor: 0,
                    boundary: BoundaryPolicy::Error,
                },
            ),
            (
                "TimeWindows",
                ScheduleSource::TimeWindows {
                    windows: vec![window],
                    default: Some(1000.0),
                    rng_state: None,
                },
            ),
            (
                "Stochastic",
                ScheduleSource::Stochastic {
                    kind: hares_types::DistributionKind::Gaussian {
                        mean: 1000.0,
                        std_dev: 0.0,
                    },
                    seed: [1_u8; 32],
                    draw_count: 0,
                    rng: ChaCha8Rng::from_seed([1_u8; 32]),
                    clamp_min: None,
                    clamp_max: None,
                },
            ),
        ];

        for (name, source) in variants {
            let mut baseline = load_at_multiplier(1.0);
            baseline.power_source = source.clone();
            let mut doubled = load_at_multiplier(2.0);
            doubled.power_source = source;
            let baseline_w = step_w(&mut baseline, &env);
            let doubled_w = step_w(&mut doubled, &env);
            assert!(
                (baseline_w - 1000.0).abs() < 1e-9,
                "{name}: the source's own value must be the unscaled baseline, got {baseline_w}"
            );
            assert!(
                (doubled_w - 2.0 * baseline_w).abs() <= 1e-9 * baseline_w,
                "{name}: usage_multiplier 2.0 must double the draw, got {doubled_w} vs {baseline_w}"
            );
        }
    }

    /// The usage multiplier scales the draw of a stochastic source linearly
    /// for every distribution: the multiplier applies to the sampled draw, so
    /// two loads at the same seed and different multipliers draw in exact
    /// proportion. The old path mutated the distribution parameters at init
    /// (Gaussian, Uniform, Exponential, Poisson) and warned without scaling
    /// `LogNormal` and `Bernoulli`.
    #[test]
    fn usage_multiplier_scales_stochastic_distributions_linearly() {
        let seed = [7_u8; 32];
        for kind in [
            hares_types::DistributionKind::Gaussian {
                mean: 10.0,
                std_dev: 2.0,
            },
            hares_types::DistributionKind::Uniform {
                low: 5.0,
                high: 15.0,
            },
            hares_types::DistributionKind::LogNormal {
                mu: 0.0,
                sigma: 1.0,
            },
            hares_types::DistributionKind::Exponential { lambda: 0.5 },
            hares_types::DistributionKind::Poisson { lambda: 3.0 },
            hares_types::DistributionKind::Bernoulli { p: 1.0 },
        ] {
            let summed = |usage_multiplier: f64| -> f64 {
                let mut eq = load_at_multiplier(usage_multiplier);
                eq.power_source = ScheduleSource::Stochastic {
                    kind: kind.clone(),
                    seed,
                    draw_count: 0,
                    rng: ChaCha8Rng::from_seed(seed),
                    clamp_min: None,
                    clamp_max: None,
                };
                let mut env = base_env();
                let mut total = 0.0;
                for _ in 0..20 {
                    total += step_w(&mut eq, &env);
                    env.current_time += ChronoDuration::minutes(15);
                }
                total
            };
            let baseline = summed(1.0);
            let doubled = summed(2.0);
            assert!(
                baseline > 0.0,
                "{kind:?}: the sampled draw must be positive to prove scaling"
            );
            assert!(
                (doubled - 2.0 * baseline).abs() <= 1e-9 * baseline,
                "{kind:?}: the draw must scale linearly, got baseline={baseline}, doubled={doubled}"
            );
        }
    }

    /// A time window's fallback and its sampled noisy value are both resolved
    /// before the usage multiplier applies. Equal seeds keep the noise streams
    /// aligned, so every doubled draw is exactly twice the baseline draw.
    #[test]
    fn usage_multiplier_scales_time_window_defaults_and_noise() {
        let seed = [17_u8; 32];
        let noisy_window = hares_types::TimeWindow::with_noise(
            hares_types::DayFilter::Any,
            0,
            1440,
            1000.0,
            hares_types::DistributionKind::Gaussian {
                mean: 0.0,
                std_dev: 100.0,
            },
            Some(0.0),
            None,
        );
        let sources = [
            ScheduleSource::TimeWindows {
                windows: Vec::new(),
                default: Some(1000.0),
                rng_state: None,
            },
            ScheduleSource::noisy_time_windows(vec![noisy_window], None, seed),
        ];

        for source in sources {
            let mut baseline = load_at_multiplier(1.0);
            baseline.power_source = source.clone();
            let mut doubled = load_at_multiplier(2.0);
            doubled.power_source = source;
            let env = base_env();
            for _ in 0..4 {
                let baseline_w = step_w(&mut baseline, &env);
                let doubled_w = step_w(&mut doubled, &env);
                assert!(baseline_w > 0.0);
                assert_eq!(
                    doubled_w,
                    2.0 * baseline_w,
                    "the multiplier must apply after the window value and noise resolve"
                );
            }
        }
    }

    /// The source's own clamp applies before the usage multiplier: a draw
    /// clamped to 5 W at a 2x multiplier reaches 10 W, so the multiplier is
    /// not silently capped by the source clamp.
    #[test]
    fn usage_multiplier_applies_after_the_source_clamp() {
        let mut eq = load_at_multiplier(2.0);
        eq.power_source = ScheduleSource::Stochastic {
            kind: hares_types::DistributionKind::Uniform {
                low: 4.0,
                high: 6.0,
            },
            seed: [11_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([11_u8; 32]),
            clamp_min: None,
            clamp_max: Some(5.0),
        };
        let w = step_w(&mut eq, &base_env());
        assert!(
            w > 5.0,
            "a 5 W source clamp must not cap the 2x scaled draw, got {w}"
        );
        assert!(
            w <= 10.0,
            "the draw is the clamped sample (<= 5 W) scaled by 2, got {w}"
        );
    }

    /// The usage multiplier scales both carriers, while a `PowerSetpoint`
    /// override stays absolute (it commands real power outside the
    /// multiplier).
    #[test]
    fn usage_multiplier_scales_both_carriers_but_not_a_power_setpoint() {
        let config = config_with_extras(
            "dual",
            "Lighting",
            &[1.0],
            &[
                (crate::config::KEY_USAGE_MULTIPLIER, 2.0.into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 500.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.electrical.net_active_w() - 2000.0).abs() < 1e-9);
        assert!((ports.fuel.get(FuelType::Gas) - 1000.0).abs() < 1e-9);

        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 750.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            (ports.electrical.net_active_w() - 750.0).abs() < 1e-9,
            "a PowerSetpoint commands absolute W, outside the usage multiplier"
        );
    }

    /// A zero usage multiplier draws nothing while leaving the schedule
    /// source untouched: the source keeps its configured structure, so a
    /// checkpoint taken at zero restores cleanly (the old init-time mutation
    /// rewrote variants and broke restore), and a corrupt (non-finite)
    /// schedule value still surfaces as an error rather than being laundered
    /// into zero.
    #[test]
    fn zero_usage_multiplier_preserves_sources_and_checkpoints() {
        let config = config_with_extras(
            "zeroed",
            "Lighting",
            &[1.0],
            &[
                (crate::config::KEY_USAGE_MULTIPLIER, 0.0.into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        assert_eq!(
            eq.power_source,
            ScheduleSource::Constant(1000.0),
            "the source keeps its configured value at a zero multiplier"
        );
        assert_eq!(step_w(&mut eq, &env), 0.0);

        let blob = eq.save_state().unwrap();
        let mut restored =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        restored.init(&config, &env).unwrap();
        restored.load_state(&blob).unwrap();
        assert_eq!(step_w(&mut restored, &env), 0.0);

        // Stateful stochastic sources are not corrupted at a zero
        // multiplier: the old init-time mutation divided an Exponential's
        // lambda by the multiplier (producing `inf` at zero), so these
        // sources must still sample and draw nothing after scaling.
        for kind in [
            hares_types::DistributionKind::Exponential { lambda: 0.5 },
            hares_types::DistributionKind::Poisson { lambda: 3.0 },
            hares_types::DistributionKind::Uniform {
                low: 5.0,
                high: 15.0,
            },
        ] {
            let source = || ScheduleSource::Stochastic {
                kind: kind.clone(),
                seed: [13_u8; 32],
                draw_count: 0,
                rng: ChaCha8Rng::from_seed([13_u8; 32]),
                clamp_min: None,
                clamp_max: None,
            };
            let mut zeroed = load_at_multiplier(0.0);
            zeroed.power_source = source();
            assert_eq!(step_w(&mut zeroed, &env), 0.0);
            let checkpoint = zeroed.save_state().unwrap();

            // Restoring the zero-scaled step into an unscaled load must make
            // its next draw match the reference's second draw, not its first.
            let mut restored = load_at_multiplier(1.0);
            restored.power_source = source();
            restored.load_state(&checkpoint).unwrap();
            let restored_next_w = step_w(&mut restored, &env);

            let mut reference = load_at_multiplier(1.0);
            reference.power_source = source();
            let reference_first_w = step_w(&mut reference, &env);
            let reference_second_w = step_w(&mut reference, &env);
            assert_ne!(
                reference_first_w, reference_second_w,
                "the fixture must distinguish the first and second samples"
            );
            assert_eq!(
                restored_next_w, reference_second_w,
                "a zero multiplier must preserve stochastic checkpoint cadence"
            );
        }

        // A non-finite schedule value is rejected even at a zero multiplier:
        // the multiplier never short-circuits schedule evaluation.
        let mut corrupt = eq;
        corrupt.power_source = ScheduleSource::Constant(f64::NAN);
        let mut ports = PortSlots::from_declarations(corrupt.ports());
        assert!(
            corrupt
                .step(&env, Duration::from_secs(900), &mut ports)
                .is_err(),
            "a NaN schedule value must surface as an error at a zero multiplier too"
        );
    }

    /// The usage multiplier is validated at the config boundary: a
    /// non-finite or negative value is rejected at init instead of
    /// propagating NaN or an inverted sign into the stepped draw.
    #[test]
    fn init_rejects_non_finite_or_negative_usage_multiplier() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            let config = config_with_extras(
                "bad",
                "Lighting",
                &[1.0],
                &[
                    (crate::config::KEY_USAGE_MULTIPLIER, bad.into()),
                    (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                ],
            );
            let mut eq =
                ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
            let err = eq
                .init(&config, &base_env())
                .expect_err("an invalid usage multiplier must fail init");
            assert!(
                matches!(
                    &err,
                    hares_types::HaresError::InvalidEquipmentParameter { key, .. }
                        if key == "usage_multiplier"
                ),
                "the rejection must name the usage_multiplier key, got: {err}"
            );
        }
    }

    /// A finite schedule value scaled past `f64::MAX` is a corrupt draw, not
    /// an infinite one: the step rejects the non-finite product instead of
    /// accumulating `inf` onto the port.
    #[test]
    fn step_rejects_non_finite_overflow_of_the_scaled_draw() {
        let mut eq = load_at_multiplier(2.0);
        let env = base_env();
        eq.power_source = ScheduleSource::Constant(f64::MAX);
        let mut ports = PortSlots::from_declarations(eq.ports());
        let err = eq
            .step(&env, Duration::from_secs(900), &mut ports)
            .expect_err("a non-finite scaled draw must fail the step");
        assert!(
            matches!(err, hares_types::HaresError::Simulation(_)),
            "the overflow must surface as a simulation error, got: {err}"
        );

        // The gas carrier rejects its own non-finite overflow the same way.
        let config = config_with_extras(
            "gas-overflow",
            "Lighting",
            &[0.0],
            &[
                (crate::config::KEY_USAGE_MULTIPLIER, 2.0.into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, f64::MAX.into()),
            ],
        );
        let mut gas_eq =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        gas_eq.init(&config, &env).unwrap();
        let mut ports = PortSlots::from_declarations(gas_eq.ports());
        let err = gas_eq
            .step(&env, Duration::from_secs(900), &mut ports)
            .expect_err("a non-finite scaled gas draw must fail the step");
        assert!(
            matches!(err, hares_types::HaresError::Simulation(_)),
            "the gas overflow must surface as a simulation error, got: {err}"
        );
    }

    /// Re-init re-reads the multiplier and resets the carrier classification
    /// cleanly: a load whose new config drops the gas source returns to
    /// Electric instead of carrying the prior classification, and a repeated
    /// init leaves the stepped draw unchanged.
    #[test]
    fn reinit_is_idempotent_and_resets_the_carrier() {
        let gas_config = config_with_extras(
            "reinit",
            "Lighting",
            &[0.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 500.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(
            gas_config.clone(),
            hares_types::EndUse::LIGHTING,
            "Lighting",
        );
        let env = base_env();
        eq.init(&gas_config, &env).unwrap();
        assert_eq!(eq.descriptor().fuel, FuelType::Gas);

        let electric_config = config_with_extras(
            "reinit",
            "Lighting",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (crate::config::KEY_USAGE_MULTIPLIER, 2.0.into()),
            ],
        );
        eq.init(&electric_config, &env).unwrap();
        assert_eq!(
            eq.descriptor().fuel,
            FuelType::Electric,
            "re-init must reset the carrier when the gas source is dropped"
        );

        eq.init(&electric_config, &env).unwrap();
        assert!(
            (step_w(&mut eq, &env) - 2000.0).abs() < 1e-9,
            "repeated init must leave the non-identity scaled draw unchanged"
        );
    }

    /// `expected_mean_power_w` reports the same load the step draws: a
    /// constant load's computed mean carries the usage multiplier, and a
    /// zero multiplier reports exactly zero.
    #[test]
    fn expected_mean_power_carries_the_usage_multiplier() {
        let mut eq = load_at_multiplier(2.0);
        eq.power_source = ScheduleSource::Constant(1000.0);
        match eq.expected_mean_power_w() {
            Some(crate::ExpectedMeanPower::W(w)) => assert!(
                (w - 2000.0).abs() < 1e-9,
                "a 1 kW constant at usage_multiplier 2 has a 2 kW expected mean, got {w}"
            ),
            other => panic!("a constant load has a computable mean, got {other:?}"),
        }

        let mut zeroed = load_at_multiplier(0.0);
        zeroed.power_source = ScheduleSource::Constant(1000.0);
        assert_eq!(
            zeroed.expected_mean_power_w(),
            Some(crate::ExpectedMeanPower::W(0.0)),
            "a zero multiplier draws nothing, so the expected mean is zero"
        );
    }

    #[test]
    fn descriptor_stage_capabilities_and_telemetry_fields_match_contract() {
        let config = config_with_schedule("s", "Lighting", &[1.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        eq.init(&config, &base_env()).unwrap();
        assert_eq!(
            eq.descriptor().stage,
            hares_types::ExecutionStage::Independent
        );
        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::LOAD_FRACTION)
        );
        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::MODE_OVERRIDE)
        );
        assert!(
            eq.descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::POWER_SETPOINT)
        );
        let names: Vec<&str> = eq
            .descriptor()
            .telemetry_fields
            .iter()
            .map(TelemetryField::name_as_str)
            .collect();
        assert!(names.contains(&tk::ELECTRIC_KW));
        assert!(names.contains(&tk::TOTAL_SENSIBLE_GAIN_W));
        assert!(names.contains(&tk::LATENT_GAIN_W));
        assert!(names.contains(&tk::FUEL_INPUT_W));
    }

    #[test]
    fn registry_includes_scheduled_load_aliases() {
        let registry = EquipmentRegistry::new();
        assert!(registry.get("Lighting").is_some());
        assert!(registry.get("Plug Loads").is_some());
        assert!(registry.get("Other").is_some());
    }

    /// Over the static registry: every template with a dedicated standard
    /// end-use constant must not register as `EndUse::OTHER`, so energy
    /// disaggregates by HPXML-aligned end use. This replaced the gated
    /// construction warn (`check_other_end_use_for_known_template`): the
    /// registry is static, so the property is a unit test. The documented
    /// OTHER users are pinned: the generic "Other" template, "Well Pump"
    /// (no dedicated constant) and "Gas Fireplace" (no HPXML end use).
    #[test]
    fn registry_templates_with_dedicated_end_use_do_not_use_other() {
        use crate::config::ConfigValue;
        use hares_types::EndUse as Eu;

        let registry = EquipmentRegistry::new();
        let config = |name: &str| {
            let mut raw: HashMap<String, ConfigValue> = HashMap::new();
            raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
            raw.insert(KEY_POWER_CONSTANT_W.to_string(), 1000.0.into());
            raw.insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 1.0.into());
            EquipmentConfig::raw(name.to_string(), name.to_string(), raw)
        };
        let end_use_of = |name: &str| {
            let factory = registry.get(name).expect(name);
            let eq = factory(config(name));
            eq.descriptor().end_use.clone()
        };

        assert_ne!(end_use_of("Refrigerator"), Eu::OTHER);
        assert_ne!(end_use_of("Freezer"), Eu::OTHER);
        assert_ne!(end_use_of("MELs"), Eu::OTHER);
        assert_ne!(end_use_of("TV"), Eu::OTHER);
        assert_ne!(end_use_of("Pool Pump"), Eu::OTHER);
        assert_ne!(end_use_of("Pool Heater"), Eu::OTHER);
        assert_ne!(end_use_of("Spa Pump"), Eu::OTHER);
        assert_ne!(end_use_of("Spa Heater"), Eu::OTHER);
        assert_ne!(end_use_of("Gas Grill"), Eu::OTHER);
        assert_ne!(end_use_of("Ceiling Fan"), Eu::OTHER);
        assert_ne!(end_use_of("Gas Lighting"), Eu::OTHER);
        assert_ne!(end_use_of("Lighting"), Eu::OTHER);
        assert_ne!(end_use_of("Plug Loads"), Eu::OTHER);

        assert_eq!(end_use_of("Other"), Eu::OTHER);
        assert_eq!(end_use_of("Well Pump"), Eu::OTHER);
        assert_eq!(end_use_of("Gas Fireplace"), Eu::OTHER);
    }

    #[test]
    fn pool_pump_template_uses_pool_pump_end_use() {
        let config = config_with_extras("pp", "Pool Pump", &[1.0], &[]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::POOL_PUMP, "Pool Pump");
        assert_eq!(eq.descriptor().end_use, hares_types::EndUse::POOL_PUMP);
        assert_ne!(eq.descriptor().end_use, hares_types::EndUse::OTHER);
    }

    #[test]
    fn pool_heater_template_uses_pool_heater_end_use() {
        let config = config_with_extras("ph", "Pool Heater", &[1.0], &[]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::POOL_HEATER, "Pool Heater");
        assert_eq!(eq.descriptor().end_use, hares_types::EndUse::POOL_HEATER);
        assert_ne!(eq.descriptor().end_use, hares_types::EndUse::OTHER);
    }

    #[test]
    fn spa_pump_template_uses_spa_pump_end_use() {
        let config = config_with_extras("sp", "Spa Pump", &[1.0], &[]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::SPA_PUMP, "Spa Pump");
        assert_eq!(eq.descriptor().end_use, hares_types::EndUse::SPA_PUMP);
        assert_ne!(eq.descriptor().end_use, hares_types::EndUse::OTHER);
    }

    #[test]
    fn spa_heater_template_uses_spa_heater_end_use() {
        let config = config_with_extras("sh", "Spa Heater", &[1.0], &[]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::SPA_HEATER, "Spa Heater");
        assert_eq!(eq.descriptor().end_use, hares_types::EndUse::SPA_HEATER);
        assert_ne!(eq.descriptor().end_use, hares_types::EndUse::OTHER);
    }

    #[test]
    fn gas_grill_template_uses_cooking_end_use() {
        let config = config_with_extras("gg", "Gas Grill", &[1.0], &[]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::COOKING, "Gas Grill");
        assert_eq!(eq.descriptor().end_use, hares_types::EndUse::COOKING);
        assert_ne!(eq.descriptor().end_use, hares_types::EndUse::OTHER);
    }

    #[test]
    fn ceiling_fan_template_uses_ceiling_fan_end_use() {
        let config = config_with_extras("cf", "Ceiling Fan", &[1.0], &[]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::CEILING_FAN, "Ceiling Fan");
        assert_eq!(eq.descriptor().end_use, hares_types::EndUse::CEILING_FAN);
        assert_ne!(eq.descriptor().end_use, hares_types::EndUse::VENTILATION);
    }

    #[test]
    fn load_fraction_scales_gas_output() {
        let config = config_with_extras(
            "s",
            "Gas Grill",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 1000.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::COOKING, "Gas Grill");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.5 })
            .unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let expected_gas_w = 1000.0 * 0.5;
        assert!(
            (ports.fuel.get(FuelType::Gas) - expected_gas_w).abs() < 1e-6,
            "gas_w={} expected={expected_gas_w}",
            ports.fuel.get(FuelType::Gas)
        );
    }

    #[test]
    fn month_multiplier_zeroes_schedule_in_target_month() {
        let config = config_with_extras(
            "Ceiling Fan",
            "Ceiling Fan",
            &[2.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (&format!("{KEY_MONTH_MULTIPLIER_PREFIX}0"), 0.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::CEILING_FAN,
            "Ceiling Fan",
        );
        let mut env = base_env();
        // Step in January
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid UTC timestamp");
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "January output should be zero"
        );

        // Confirm non-January still produces output
        let mut env_march = base_env();
        env_march.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 3, 1, 0, 0, 0)
            .single()
            .expect("valid UTC timestamp");
        eq.init(&config, &env_march).unwrap();
        ports.zero();
        eq.step(&env_march, Duration::from_secs(900), &mut ports)
            .unwrap();
        assert!(
            ports.electrical.net_active_w() > 0.0,
            "March output should be non-zero"
        );
    }

    #[test]
    fn civil_time_shifts_month_multiplier_lookup() {
        let config = config_with_extras(
            "Ceiling Fan",
            "Ceiling Fan",
            &[2.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (&format!("{KEY_MONTH_MULTIPLIER_PREFIX}1"), 0.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::CEILING_FAN,
            "Ceiling Fan",
        );
        let mut env = base_env();
        // 2026-01-31 23:30 standard is January; its civil clock rolls into
        // February, whose multiplier is zero.
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 1, 31, 23, 30, 0)
            .single()
            .expect("valid UTC timestamp");
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        env.dst_offset_secs = 0;
        ports.zero();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            ports.electrical.net_active_w() > 0.0,
            "January standard-time output should be non-zero"
        );

        env.dst_offset_secs = 3600;
        ports.zero();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "the civil February multiplier must zero the load"
        );
    }

    #[test]
    fn an_absolute_radiative_fraction_leaves_the_rest_of_sensible_convective() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.5.into()),
                (KEY_RADIATIVE_GAIN_FRACTION, 0.2.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.thermal[0].sensible_gain_w - 300.0).abs() < 1e-9);
        assert!((ports.thermal[0].radiant_gain_w - 200.0).abs() < 1e-9);
    }

    #[test]
    fn sensible_plus_latent_exceeding_one_is_rejected() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.7.into()),
                (KEY_LATENT_GAIN_FRACTION, 0.5.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("must not exceed 1.0"),
            "expected validation error, got: {err}"
        );
    }

    #[test]
    fn zip_v0_normalizes_voltage() {
        // With v0=1.0, v=0.95: v_norm=0.95. With v0=0.95, v=0.95: v_norm=1.0 → pure P load.
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[2.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(ZipLoad {
            v0: 0.95,
            ..real_only_zip(0.2, 0.3, 0.5)
        });
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        env.grid.voltage_pu = 0.95;
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        // v_norm = 0.95 / 0.95 = 1.0; zip_multiplier = 0.2*1 + 0.3*1 + 0.5 = 1.0
        assert!((ports.electrical.net_active_w() - 2000.0).abs() < 10.0);
    }

    #[test]
    fn exterior_equipment_has_no_zone_assignment() {
        let config = config_no_zone("Exterior Lighting", "Exterior Lighting", &[1.0]);
        let eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Exterior Lighting",
        );
        assert!(
            eq.descriptor().zone.is_none(),
            "Exterior equipment without explicit zone_id should have no zone"
        );
    }

    trait TelemetryFieldExt {
        fn name_as_str(&self) -> &str;
    }

    impl TelemetryFieldExt for TelemetryField {
        fn name_as_str(&self) -> &str {
            &self.name
        }
    }

    #[test]
    fn reactive_zip_coefficients_produce_correct_var() {
        // zq=0, iq=0, pq=1 → reactive_base = 1.0 at any voltage.
        // pf=0.8 → tan(acos(0.8)) = 0.75; reactive = real_w * 0.75 * 1.0.
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[2.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(ZipLoad::reactive_only(0.0, 0.0, 1.0, 0.8));
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        // real_w = 2000 (all-P load at nominal voltage); reactive = 2000 * 0.75 * 1.0 = 1500 var
        assert!((ports.electrical.reactive_power_var - 1500.0).abs() < 1e-9);
    }

    #[test]
    fn reactive_zip_default_produces_zero_var() {
        // A class with no ZIP defaults falls back to constant_power()
        // (pf=0.0 sentinel), so reactive_power=0. "TV" used to be the
        // example here, but it now has a class-table row (MELs values), so
        // use a name that is genuinely absent from the table.
        let config = config_with_extras(
            "s",
            "Custom Bench Load",
            &[3.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.reactive_power_var, 0.0);
    }

    #[test]
    fn tv_class_defaults_produce_nonzero_reactive() {
        // "TV" (HPXML PlugLoadType="TV other", split out of plug loads) has
        // a class-table row inheriting the MELs values (pf 0.8), so a
        // running TV must emit reactive power — regression test for the
        // gap where TV fell to constant_power() and Q ≡ 0 despite a
        // continuous draw.
        let config = config_with_extras(
            "s",
            "TV",
            &[3.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::PLUG_LOADS, "TV");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        // At nominal voltage the MELs reactive base sums to ~1, so
        // Q ≈ P · tan(acos(0.8)).
        let expected = 3000.0 * 0.8_f64.acos().tan();
        assert!(
            (ports.electrical.reactive_power_var - expected).abs() < 1e-6,
            "TV reactive = {}, expected ≈ {expected}",
            ports.electrical.reactive_power_var
        );
    }

    #[test]
    fn reactive_zip_voltage_sensitivity() {
        // zq=1, iq=0, pq=0 → reactive_base = v_norm².
        // pf=0.9 → tan(acos(0.9)) ≈ 0.4843; reactive = real_w * 0.4843 * v_norm².
        // Pure-P real ZIP (zp=0, ip=0, pp=1) keeps real_w independent of voltage.
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(ZipLoad::reactive_only(1.0, 0.0, 0.0, 0.9));
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        env.grid.voltage_pu = 0.9;
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let v_norm = 0.9_f64;
        // real_w = 1.0 (pure-P real ZIP); reactive = 1.0 * tan(acos(0.9)) * v_norm²
        let tan_phi = 0.9_f64.clamp(-1.0, 1.0).acos().tan();
        let expected_var = tan_phi * v_norm * v_norm * 1000.0;
        assert!(
            (ports.electrical.reactive_power_var - expected_var).abs() < 1e-9,
            "reactive={} expected={expected_var}",
            ports.electrical.reactive_power_var
        );
    }

    #[test]
    fn pf_1_0_produces_zero_reactive_power_at_nominal_voltage() {
        // pf=1.0 → tan(acos(1.0)) = 0.0 → reactive power must be zero.
        // Regression: before the fix, pf was treated as a raw multiplier,
        // so pf=1.0 produced reactive = real * 1.0 instead of 0.0.
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[5.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(ZipLoad::reactive_only(0.0, 0.0, 1.0, 1.0));
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!(
            ports.electrical.reactive_power_var.abs() < 1e-12,
            "pf=1.0 should produce zero reactive power, got {}",
            ports.electrical.reactive_power_var
        );
    }

    #[test]
    fn pf_0_99_produces_correct_reactive_power_ratio() {
        // Regression: before the fix, pf=0.99 produced reactive ≈ 0.99× real
        // (a 7× overestimate). The correct ratio is tan(acos(0.99)) ≈ 0.1425.
        let zip = ZipLoad::reactive_only(0.0, 0.0, 1.0, 0.99);
        let p_w = 4.0;
        let (_real_w, reactive_var) = zip.apply(p_w, 1.0);
        let tan_phi = 0.99_f64.clamp(-1.0, 1.0).acos().tan();
        let expected_reactive = p_w * tan_phi;
        assert!(
            (reactive_var - expected_reactive).abs() < 1e-12,
            "pf=0.99: expected reactive {expected_reactive} ≈ 0.1425× real, got {reactive_var}"
        );
        // Confirm the bug is fixed: reactive should be ~14% of real, not ~99%.
        let ratio = reactive_var / p_w;
        assert!(
            ratio < 0.20,
            "pf=0.99: reactive/real ratio {ratio} should be < 0.20 (was 0.99 before fix)"
        );
    }

    #[test]
    fn pf_1_0_produces_zero_reactive_at_any_voltage() {
        // pf=1.0 → tan(acos(1.0)) = 0.0 → reactive zero regardless of voltage.
        for voltage_pu in [0.8, 0.9, 0.95, 1.0, 1.05] {
            let zip = ZipLoad {
                zp: 0.2,
                ip: 0.3,
                pp: 0.5,
                v0: 1.0,
                zq: 0.15,
                iq: 0.35,
                pq: 0.5,
                pf: 1.0,
            };
            let (_real_w, reactive_var) = zip.apply(3.0, voltage_pu);
            assert!(
                reactive_var.abs() < 1e-12,
                "pf=1.0 at v={voltage_pu}: reactive should be 0, got {reactive_var}"
            );
        }
    }

    #[test]
    fn reactive_zip_invalid_sum_is_rejected() {
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[1.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(ZipLoad::reactive_only(0.3, 0.3, 0.3, 0.9)); // reactive sum = 0.9
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let err = eq.init(&config, &base_env()).unwrap_err();
        assert!(
            err.to_string().contains("reactive ZIP coefficients"),
            "expected reactive ZIP validation error, got: {err}"
        );
    }

    /// Bit-identity regression for the ZIP migration: stepping a
    /// ScheduledLoad through the canonical `resolve_zip` path must produce
    /// (P, Q) bit-identical to the legacy `ZipCoefficients::apply`
    /// arithmetic, whose table constants are pinned literally here.
    #[test]
    fn migrated_zip_path_is_bit_identical_to_legacy_class_table() {
        // (class, z, i, p, zq, iq, pq, pf) rows copied verbatim from the
        // deleted `zip_coefficients_from_class` table.
        let legacy_rows: &[(&str, [f64; 7])] = &[
            ("Lighting", [0.54, 0.5, -0.04, 0.46, 0.51, 0.03, 1.0]),
            (
                "Refrigerator",
                [5.03, -8.48, 4.45, 17.44, -28.62, 12.18, 0.8],
            ),
            (
                "MELs",
                [
                    0.361_47, -0.085_83, 0.724_36, 8.399_85, -14.167_7, 6.767_85, 0.8,
                ],
            ),
            ("Well Pump", [0.72, -0.98, 1.26, 14.78, -23.71, 9.93, 0.84]),
            ("Ceiling Fan", [0.26, 0.9, -0.16, 0.5, 0.62, -0.12, 0.87]),
        ];
        let schedule_kw = 2.375;
        for (class, row) in legacy_rows {
            for voltage_pu in [0.9, 1.0, 1.1] {
                let config = config_with_extras(
                    "s",
                    class,
                    &[schedule_kw],
                    &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
                );
                let mut eq =
                    ScheduledLoad::new(config.clone(), hares_types::EndUse::OTHER, "Other");
                let mut env = base_env();
                env.grid.voltage_pu = voltage_pu;
                eq.init(&config, &env).unwrap();

                let mut ports = PortSlots {
                    thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
                    ..PortSlots::default()
                };
                eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

                // Legacy ZipCoefficients::apply arithmetic, expression for
                // expression (scheduled_load.rs pre-migration), except at
                // the reference voltage, where the corrected model's
                // multiplier is exactly 1.0 (the declared pure
                // redistribution; the validated coefficient sums' last-ulp
                // residue at v = 1 is arithmetic, not physics).
                let [z, i, p_coeff, zq, iq, pq, pf] = *row;
                let v_norm = voltage_pu / 1.0;
                let raw_multiplier = z * v_norm * v_norm + i * v_norm + p_coeff;
                let zip_multiplier = if voltage_pu == 1.0 {
                    1.0
                } else {
                    raw_multiplier
                };
                // The W-world arithmetic, expression for expression with
                // the ZIP apply: the helper's schedule value enters in kW
                // and converts once (× 1000), the multiplier applies on the
                // W value.
                let expected_real_w = schedule_kw * 1000.0 * zip_multiplier;
                let reactive_base = zq * v_norm * v_norm + iq * v_norm + pq;
                let expected_reactive = if pf.abs() < 1e-9 {
                    0.0
                } else {
                    let tan_phi = pf.clamp(-1.0, 1.0).acos().tan();
                    expected_real_w * tan_phi * reactive_base
                };
                let expected_active_w = expected_real_w;

                assert_eq!(
                    ports.electrical.load_power_w.to_bits(),
                    expected_active_w.to_bits(),
                    "{class} at v={voltage_pu}: active power diverged from legacy \
                     ({} vs {expected_active_w})",
                    ports.electrical.load_power_w
                );
                assert_eq!(
                    ports.electrical.reactive_power_var.to_bits(),
                    expected_reactive.to_bits(),
                    "{class} at v={voltage_pu}: reactive power diverged from legacy \
                     ({} vs {expected_reactive})",
                    ports.electrical.reactive_power_var
                );
            }
        }
    }

    /// A load that gives heat to a zone must have that zone: garage
    /// lighting in a building with no garage zone fails init naming the
    /// load and the missing role, instead of dropping its heat.
    #[test]
    fn heat_giving_load_errors_when_its_zone_role_is_missing() {
        let mut config = base_config_for_zone_test("Garage Lighting", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.5.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Garage Lighting",
        );
        let err = eq
            .init(&config, &base_env())
            .expect_err("garage lighting with gains and no garage zone must fail init");
        let message = err.to_string();
        assert!(
            message.contains("Garage Lighting") && message.contains("Garage"),
            "the error must name the load and its zone role, got: {message}"
        );
    }

    /// With no zone_id and no dwelling zone map a heat-giving load has no
    /// zone to heat.
    #[test]
    fn heat_giving_load_errors_without_a_zone_or_zone_map() {
        let mut config = base_config_for_zone_test("Refrigerator", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.5.into());
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::REFRIGERATION,
            "Refrigerator",
        );
        eq.init(&config, &base_env())
            .expect_err("a heat-giving load with no zone must fail init");
    }

    /// A load that gives no heat to any zone needs none.
    #[test]
    fn load_without_zone_gains_needs_no_zone() {
        let mut config = base_config_for_zone_test("Garage Lighting", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Garage Lighting",
        );
        eq.init(&config, &base_env()).unwrap();
        assert_eq!(eq.descriptor().zone, None);
    }

    #[test]
    fn garage_name_auto_routes_to_garage_zone() {
        let mut config = base_config_for_zone_test("Garage Lighting", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(3),
                "garage",
                hares_types::SpaceKind::Garage,
                hares_types::Conditioning::Unconditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Garage Lighting",
        );
        eq.init(&config, &env_with_zone(ZoneId(3))).unwrap();
        assert_eq!(
            eq.descriptor().zone,
            Some(ZoneId(3)),
            "Garage equipment should auto-route via ZoneMap to ZoneId(3)"
        );
    }

    #[test]
    fn basement_name_auto_routes_to_basement_zone() {
        let mut config = base_config_for_zone_test("Basement Lighting", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(4),
                "foundation",
                hares_types::SpaceKind::Foundation,
                hares_types::Conditioning::Unconditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Basement Lighting",
        );
        eq.init(&config, &env_with_zone(ZoneId(4))).unwrap();
        assert_eq!(
            eq.descriptor().zone,
            Some(ZoneId(4)),
            "Basement equipment should auto-route via ZoneMap to ZoneId(4)"
        );
    }

    #[test]
    fn indoor_equipment_defaults_to_indoor_zone_via_zone_map() {
        let mut config = base_config_for_zone_test("Refrigerator", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(5),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::REFRIGERATION,
            "Refrigerator",
        );
        eq.init(&config, &env_with_zone(ZoneId(5))).unwrap();
        assert_eq!(
            eq.descriptor().zone,
            Some(ZoneId(5)),
            "Indoor equipment should resolve to ZoneMap Indoor role (ZoneId(5))"
        );
    }

    /// A zone map entry the environment does not hold would drop the load's
    /// heat every step: init fails naming the load.
    #[test]
    fn zone_map_zone_missing_from_the_environment_fails_init() {
        let mut config = base_config_for_zone_test("Refrigerator", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 1.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(5),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::REFRIGERATION,
            "Refrigerator",
        );
        let err = eq
            .init(&config, &base_env())
            .expect_err("a zone the environment lacks must fail init");
        assert!(err.to_string().contains("Refrigerator"), "got: {err}");
    }

    fn env_with_zone(zone: ZoneId) -> EnvironmentState {
        let mut env = base_env();
        let mut extra = env.zones[0].clone();
        extra.id = zone;
        env.zones.push(extra);
        env
    }

    #[test]
    fn zone_map_missing_role_leaves_zone_none() {
        let mut config = base_config_for_zone_test("Garage Lighting", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        // No Garage entry — zone should remain None.
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Garage Lighting",
        );
        eq.init(&config, &base_env()).unwrap();
        assert!(
            eq.descriptor().zone.is_none(),
            "Equipment should have no zone when ZoneMap lacks the matching role"
        );
    }

    /// Regression test for Outdoor/Exterior equipment routed via ZoneMap.
    /// Without the outdoor/exclusion guard in resolve_load_zone(), outdoor-named
    /// equipment would be routed to the indoor zone because it doesn't match any
    /// specific role keyword.
    #[test]
    fn outdoor_equipment_ignored_by_zone_map() {
        let mut config = base_config_for_zone_test("Exterior Lighting", &[1.0]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::LIGHTING,
            "Exterior Lighting",
        );
        eq.init(&config, &base_env()).unwrap();
        assert!(
            eq.descriptor().zone.is_none(),
            "Exterior equipment should have no zone even when ZoneMap is present"
        );
    }

    /// Regression test: EV equipment must not receive a zone from ZoneMap.
    /// EV charging occurs outside the building envelope; the end-use-based
    /// exclusion in resolve_zone_from_map() must prevent ZoneMap routing.
    #[test]
    fn ev_equipment_ignored_by_zone_map() {
        let mut config = base_config_for_zone_test("Scheduled EV", &[3.5]);
        config
            .test_extras_mut()
            .insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        let mut zone_map = ZoneMap::new();
        zone_map
            .insert(hares_types::ZoneRecord::new(
                ZoneId(1),
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ))
            .expect("unique zone record");
        config.zone_map = Some(zone_map);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::EV, "Scheduled EV");
        eq.init(&config, &base_env()).unwrap();
        assert!(
            eq.descriptor().zone.is_none(),
            "EV equipment must have no zone even when ZoneMap is present"
        );
    }

    /// Creates a minimal `EquipmentConfig` without a `zone_id` key for
    /// ZoneMap-based routing tests.
    fn base_config_for_zone_test(name: &str, schedule: &[f64]) -> EquipmentConfig {
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert(KEY_POWER_SCHEDULE_SOURCE.to_string(), "constant".into());
        // The tests' schedule values are the kW working values they
        // reason in; the raw key enters in W.
        raw.insert(
            KEY_POWER_CONSTANT_W.to_string(),
            (schedule.first().copied().unwrap_or(0.0) * 1000.0).into(),
        );
        EquipmentConfig::raw(name.to_string(), name.to_string(), raw)
    }

    #[test]
    fn explicit_zone_id_overrides_auto_routing() {
        let config = config_with_schedule("Garage Lighting", "Garage Lighting", &[1.0]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::LIGHTING, "Garage Lighting");
        assert_eq!(
            eq.descriptor().zone,
            Some(ZoneId(1)),
            "Explicit zone_id should take precedence over name-based auto-routing"
        );
    }

    #[test]
    fn explicit_zone_id_overrides_outdoor_name_routing() {
        let config = config_with_schedule("Outdoor Sauna Heater", "Other", &[1.0]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::OTHER, "Other");
        assert_eq!(
            eq.descriptor().zone,
            Some(ZoneId(1)),
            "Explicit zone_id should override 'outdoor' name-based routing"
        );
    }

    #[test]
    fn outdoor_name_without_explicit_zone_has_no_zone() {
        let config = config_no_zone("Outdoor Light", "Other", &[1.0]);
        let eq = ScheduledLoad::new(config, hares_types::EndUse::OTHER, "Other");
        assert!(
            eq.descriptor().zone.is_none(),
            "Outdoor name without explicit zone_id should produce zone=None"
        );
    }

    // --- Scheduled EV registration tests (Ticket 2) ---

    #[test]
    fn scheduled_ev_resolves_from_registry() {
        let registry = EquipmentRegistry::new();
        assert!(
            registry.get("Scheduled EV").is_some(),
            "Scheduled EV must be registered in the equipment registry"
        );
    }

    #[test]
    fn scheduled_ev_has_no_zone() {
        let registry = EquipmentRegistry::new();
        let config = config_with_schedule("Scheduled EV", "Scheduled EV", &[3.5]);
        let factory = registry
            .get("Scheduled EV")
            .expect("Scheduled EV registered");
        let eq = factory(config);
        assert!(
            eq.descriptor().zone.is_none(),
            "Scheduled EV must have zone=None (charging occurs outside building envelope)"
        );
    }

    #[test]
    fn scheduled_ev_has_ev_end_use() {
        let registry = EquipmentRegistry::new();
        let config = config_with_schedule("Scheduled EV", "Scheduled EV", &[3.5]);
        let factory = registry
            .get("Scheduled EV")
            .expect("Scheduled EV registered");
        let eq = factory(config);
        assert_eq!(
            eq.descriptor().end_use,
            hares_types::EndUse::EV,
            "Scheduled EV must carry EndUse::EV"
        );
    }

    // --- Reactive power telemetry tests ---

    #[test]
    fn zip_reactive_power_emitted_to_telemetry() {
        // Iq=0.8 (pure current reactive term), pq=0.2, zq=0, pf=0.9 at nominal voltage v=1.0.
        // reactive_base = zq*v² + iq*v + pq = 0.0 + 0.8*1.0 + 0.2 = 1.0
        // pf=0.9 → tan(acos(0.9)) ≈ 0.4843; reactive_var = real_w * 0.4843 * reactive_base
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[2.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(ZipLoad::reactive_only(0.0, 0.8, 0.2, 0.9));
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let tan_phi = 0.9_f64.clamp(-1.0, 1.0).acos().tan();
        let expected_var = 2000.0_f64 * tan_phi * (0.0 + 0.8 * 1.0 + 0.2);
        let telemetry_var = eq
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("reactive_power_var must be present in telemetry");
        assert!(
            (telemetry_var - expected_var).abs() < 1e-9,
            "telemetry reactive_power_var={telemetry_var} expected={expected_var}"
        );
        // Confirm telemetry matches port accumulation.
        assert!(
            (telemetry_var - ports.electrical.reactive_power_var).abs() < 1e-9,
            "telemetry must match port accumulation: telemetry={telemetry_var} port={}",
            ports.electrical.reactive_power_var
        );
    }

    #[test]
    fn reactive_power_telemetry_zero_without_zip() {
        // A class absent from the ZIP table falls back to constant_power()
        // (pf=0.0 sentinel), so reactive power is always zero. ("TV" used to
        // be the example, but it now has a class-table row.)
        let config = config_with_schedule("s", "Custom Bench Load", &[5.0]);
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let telemetry_var = eq
            .telemetry()
            .get(tk::REACTIVE_POWER_KVAR)
            .expect("reactive_power_var must be present in telemetry even when zero");
        assert_eq!(
            telemetry_var, 0.0,
            "reactive_power_var telemetry must be 0.0 when no ZIP coefficients configured"
        );
    }

    #[test]
    fn nan_schedule_value_must_not_degrade_to_silent_zero_draw() {
        // A caller can construct a constant source containing NaN directly.
        // Without the source's finiteness guard, `raw_schedule_w > 0.0` is
        // false for NaN, so corrupted data silently becomes "no load": the
        // dwelling under-reports consumption with no signal to the caller.
        // The honest degradation is an error, not 0.0 kW indistinguishable
        // from a real zero.
        let config = config_with_schedule("s", "Lighting", &[f64::NAN]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        let result = eq.step(&env, Duration::from_secs(900), &mut ports);
        assert!(
            result.is_err(),
            "a NaN schedule value must surface as an error, not a silent 0.0 kW draw"
        );
    }

    #[test]
    fn column_sourced_load_with_zeroed_months_must_not_publish_unscaled_column_weight() {
        // `step()` scales every draw by the runtime month multipliers
        // (`raw * load_fraction * month_scale`) regardless of whether the
        // power source is a constant or a schedule column. The constant
        // arm of `expected_mean_power_w` scales its published expectation
        // by the mean multiplier; the column arm defers to
        // `ExpectedMeanPower::ScheduleColumn`, whose premise weight is the
        // *unscaled* column mean — the same published-expectation vs step
        // contradiction on the other arm of the same method. With all
        // twelve months zeroed the equipment draws nothing year-round, so
        // the honest publication is zero or an explicit "not computable",
        // never a deferral the premise aggregation weights by a draw the
        // equipment can never take.
        let mut extras: Vec<(String, crate::config::ConfigValue)> = vec![
            (KEY_POWER_SCHEDULE_SOURCE.to_string(), "column".into()),
            (KEY_POWER_SCHEDULE_COL.to_string(), 1.0.into()),
            (KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into()),
        ];
        for month in 0..12 {
            extras.push((format!("month_multiplier_{month}"), 0.0.into()));
        }
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Seasonal Pump", "Seasonal Pump", &[0.0], &extras_ref);
        let mut eq =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::OTHER, "Seasonal Pump");
        let mut env = base_env();
        env.domains.schedule.set_from(&DomainUpdate {
            domain_id: SCHEDULE_DOMAIN_ID,
            zone_temperatures_c: vec![],
            // The schedule columns are W (SI): 2.5 kW, 7.25 kW.
            custom_payload: Some(vec![2500.0, 7250.0]),
            interzone_exchanges: Vec::new(),
        });
        eq.init(&config, &env).unwrap();

        // Ground the equipment's own model: month zeroing applies to the
        // column draw exactly as it does to a constant.
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "every month is zeroed; the column draw must be suppressed"
        );

        match eq.expected_mean_power_w() {
            None => {}
            Some(crate::ExpectedMeanPower::W(kw)) => assert!(
                kw.abs() < 1e-12,
                "a load zeroed in every month has zero expected draw, got {kw}"
            ),
            other => panic!(
                "a zeroed column-sourced load must not defer its unscaled \
                 column mean to the premise aggregate, got {other:?}"
            ),
        }
    }

    #[test]
    fn column_sourced_load_with_identity_month_multipliers_keeps_column_deferral() {
        // Identity multipliers change nothing at step, so the column
        // deferral remains the honest expectation — the premise aggregate
        // weights the load by the column mean, which is what it draws.
        let mut extras: Vec<(String, crate::config::ConfigValue)> = vec![
            (KEY_POWER_SCHEDULE_SOURCE.to_string(), "column".into()),
            (KEY_POWER_SCHEDULE_COL.to_string(), 1.0.into()),
            (KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into()),
        ];
        for month in 0..12 {
            extras.push((format!("month_multiplier_{month}"), 1.0.into()));
        }
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Lighting", "Lighting", &[0.0], &extras_ref);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        match eq.expected_mean_power_w() {
            Some(crate::ExpectedMeanPower::ScheduleColumn {
                col_idx: 1,
                scale: 1.0,
            }) => {}
            other => panic!(
                "identity multipliers change no draw; the column deferral \
                 must be preserved, got {other:?}"
            ),
        }
    }

    /// A column source with no runtime month multipliers defers with the
    /// configured and runtime usage multipliers as its scale.
    #[test]
    fn column_deferral_carries_configured_and_runtime_usage_multipliers() {
        let extras = [
            (KEY_POWER_SCHEDULE_SOURCE, "column".into()),
            (KEY_POWER_SCHEDULE_COL, 2.0.into()),
            (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
            (crate::config::KEY_USAGE_MULTIPLIER, 3.0.into()),
        ];
        let config = config_with_extras("Lighting", "Lighting", &[0.0], &extras);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        eq.init(&config, &base_env()).unwrap();
        let deferred = |scale| Some(crate::ExpectedMeanPower::ScheduleColumn { col_idx: 2, scale });
        assert_eq!(eq.expected_mean_power_w(), deferred(3.0));

        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 1.0 })
            .unwrap();
        assert_eq!(eq.expected_mean_power_w(), deferred(3.0));
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        assert_eq!(eq.expected_mean_power_w(), deferred(6.0));
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        assert_eq!(
            eq.expected_mean_power_w(),
            Some(crate::ExpectedMeanPower::W(0.0))
        );
        eq.apply_control(&ControlSignal::UsageMultiplier {
            multiplier: f64::MAX,
        })
        .unwrap();
        assert_eq!(eq.expected_mean_power_w(), None);
    }

    /// A uniform runtime month multiplier folds into the deferred column
    /// scale together with the usage multiplier: the premise aggregate then
    /// weights the column by exactly the factor `step()` applies.
    #[test]
    fn column_scale_folds_usage_and_uniform_month_multipliers() {
        let mut extras: Vec<(String, crate::config::ConfigValue)> = vec![
            (KEY_POWER_SCHEDULE_SOURCE.to_string(), "column".into()),
            (KEY_POWER_SCHEDULE_COL.to_string(), 3.0.into()),
            (KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into()),
            (crate::config::KEY_USAGE_MULTIPLIER.to_string(), 2.0.into()),
        ];
        for month in 0..12 {
            extras.push((format!("month_multiplier_{month}"), 0.5.into()));
        }
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Lighting", "Lighting", &[0.0], &extras_ref);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        eq.init(&config, &base_env()).unwrap();

        assert_eq!(
            eq.expected_mean_power_w(),
            Some(crate::ExpectedMeanPower::ScheduleColumn {
                col_idx: 3,
                scale: 1.0,
            }),
            "usage_multiplier 2.0 times a uniform month multiplier 0.5 is scale 1.0"
        );
    }

    /// A finite usage multiplier times a finite uniform month multiplier can
    /// still overflow to a non-finite scale; the expectation must degrade to
    /// `None` rather than publish a non-finite weight.
    #[test]
    fn column_scale_overflowing_to_non_finite_is_not_computable() {
        let mut extras: Vec<(String, crate::config::ConfigValue)> = vec![
            (KEY_POWER_SCHEDULE_SOURCE.to_string(), "column".into()),
            (KEY_POWER_SCHEDULE_COL.to_string(), 0.0.into()),
            (KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into()),
            (
                crate::config::KEY_USAGE_MULTIPLIER.to_string(),
                f64::MAX.into(),
            ),
        ];
        for month in 0..12 {
            extras.push((format!("month_multiplier_{month}"), 2.0.into()));
        }
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Lighting", "Lighting", &[0.0], &extras_ref);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        eq.init(&config, &base_env()).unwrap();

        assert_eq!(
            eq.expected_mean_power_w(),
            None,
            "a scale that overflows to non-finite is not a computable weight"
        );
    }

    #[test]
    fn column_sourced_load_with_partial_month_multipliers_is_not_computable() {
        // With multipliers that vary by month, the expected mean depends on
        // which month each column step falls in — not derivable without
        // simulation. The honest answer is `None`, never an unscaled
        // deferral the premise aggregate would weight by a draw the
        // equipment does not take at that weight.
        let mut extras: Vec<(String, crate::config::ConfigValue)> = vec![
            (KEY_POWER_SCHEDULE_SOURCE.to_string(), "column".into()),
            (KEY_POWER_SCHEDULE_COL.to_string(), 1.0.into()),
            (KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into()),
        ];
        for month in 0..12 {
            let multiplier = if month == 11 { 1.0 } else { 0.0 };
            extras.push((format!("month_multiplier_{month}"), multiplier.into()));
        }
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Shoulder Pump", "Seasonal Pump", &[0.0], &extras_ref);
        let mut eq =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::OTHER, "Shoulder Pump");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        assert_eq!(
            eq.expected_mean_power_w(),
            None,
            "partial month multipliers make a column load's expectation \
             unknowable without simulation; it must be None"
        );
    }

    #[test]
    fn load_fraction_negative_is_clamped_to_zero() {
        let config = config_with_schedule("s", "Lighting", &[2.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();
        // Negative load fractions are rejected centrally; 0.0 means "off" and
        // is the correct way to zero the load through the control interface.
        eq.apply_control(&ControlSignal::LoadFraction { fraction: 0.0 })
            .unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 0.0);
    }

    #[test]
    fn non_finite_month_multiplier_fails_loudly_at_init() {
        let mut extras: Vec<(String, crate::config::ConfigValue)> =
            vec![(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into())];
        extras.push((
            "month_multiplier_3".to_string(),
            crate::config::ConfigValue::Float(f64::NAN),
        ));
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Seasonal Pump", "Seasonal Pump", &[2.0], &extras_ref);
        let mut eq =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::OTHER, "Seasonal Pump");
        let env = base_env();
        let err = eq
            .init(&config, &env)
            .expect_err("a non-finite month multiplier must fail at init");
        assert!(
            matches!(
                &err,
                hares_types::HaresError::InvalidEquipmentParameter { key, .. }
                    if key == "month_multiplier_3"
            ),
            "the rejection must name the offending key, got: {err}"
        );
    }

    #[test]
    fn expected_mean_power_accounts_for_month_multipliers() {
        // A load configured with runtime month multipliers draws
        // `constant_w * load_fraction * month_scale` each step (the
        // scaling applied in `step()`), so its expected mean draw over a
        // uniform year is the constant scaled by the mean of the twelve
        // multipliers — the same convention `ScheduleSource::mean()` uses
        // for DailyProfile month averaging. The premise-level aggregation
        // weights equipment by `expected_mean_power_w()`: publishing the
        // unscaled constant overstates a seasonal load's weight by the
        // inverse of the mean multiplier (12x here), silently skewing the
        // published premise ZIP toward that equipment's coefficients.
        let mut extras: Vec<(String, crate::config::ConfigValue)> =
            vec![(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into())];
        for month in 0..12 {
            let multiplier = if month == 11 { 1.0 } else { 0.0 };
            extras.push((format!("month_multiplier_{month}"), multiplier.into()));
        }
        let extras_ref: Vec<(&str, crate::config::ConfigValue)> = extras
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        let config = config_with_extras("Seasonal Pump", "Seasonal Pump", &[2.0], &extras_ref);
        let mut eq =
            ScheduledLoad::new(config.clone(), hares_types::EndUse::OTHER, "Seasonal Pump");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();

        // Ground the equipment's own model: the same 2 kW constant load
        // draws nothing in March (month_multiplier_2 = 0) and 2 kW in
        // December (month_multiplier_11 = 1).
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            0.0,
            "March is zeroed by month_multiplier_2 = 0"
        );
        env.current_time = FixedOffset::east_opt(0)
            .expect("UTC offset")
            .with_ymd_and_hms(2026, 12, 18, 0, 0, 0)
            .single()
            .expect("valid UTC timestamp");
        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(ports.electrical.net_active_w(), 2000.0);

        // The published expectation must describe that same load: 2 kW in
        // one month of twelve is 2/12 kW on average, not 2 kW (the mean in
        // W, SI).
        match eq.expected_mean_power_w() {
            Some(crate::ExpectedMeanPower::W(w)) => assert!(
                (w - 2000.0 / 12.0).abs() < 1e-9,
                "expected mean must be the month-scaled average 2000/12 W, got {w}"
            ),
            other => panic!(
                "a month-scaled constant load has a computable expected draw, \
                 got {other:?}"
            ),
        }
    }

    /// A daily profile's month factors are its shape; the load's month
    /// multipliers scale it on top, in its draws and its expected mean.
    #[test]
    fn month_multipliers_scale_a_daily_profile() {
        use super::{
            KEY_POWER_PROFILE_MAX_W, KEY_POWER_PROFILE_MONTH, KEY_POWER_PROFILE_WEEKDAY,
            KEY_POWER_PROFILE_WEEKEND,
        };
        use hares_types::EndUse;
        let mut raw: HashMap<String, crate::config::ConfigValue> = HashMap::new();
        raw.insert("zone_id".to_string(), 1.0.into());
        raw.insert(KEY_SENSIBLE_GAIN_FRACTION.to_string(), 0.0.into());
        raw.insert(
            KEY_POWER_SCHEDULE_SOURCE.to_string(),
            "daily_profile".into(),
        );
        raw.insert(KEY_POWER_PROFILE_MAX_W.to_string(), 2000.0.into());
        for key in [KEY_POWER_PROFILE_WEEKDAY, KEY_POWER_PROFILE_WEEKEND] {
            raw.insert(
                key.to_string(),
                crate::config::ConfigValue::FloatArray(vec![1.0; 24]),
            );
        }
        let mut profile_months = vec![1.0; 12];
        profile_months[2] = 0.5;
        raw.insert(
            KEY_POWER_PROFILE_MONTH.to_string(),
            crate::config::ConfigValue::FloatArray(profile_months),
        );
        raw.insert("month_multiplier_2".to_string(), 0.5.into());
        let config = EquipmentConfig::raw("Profile".to_string(), "Lighting".to_string(), raw);
        let mut eq = ScheduledLoad::new(config.clone(), EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            500.0,
            "March: 2 kW, times the profile's 0.5, times the multiplier's 0.5"
        );
        match eq.expected_mean_power_w() {
            Some(crate::ExpectedMeanPower::W(w)) => assert!(
                (w - 2000.0 * 11.25 / 12.0).abs() < 1e-9,
                "eleven months at 2 kW and March at 0.5 kW, got {w}"
            ),
            other => panic!("a daily profile has a computable mean, got {other:?}"),
        }
    }

    #[test]
    fn radiant_gain_fraction_splits_sensible_gain() {
        let config = config_with_extras(
            "s",
            "Lighting",
            &[0.2],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 1.0.into()),
                (KEY_RADIATIVE_GAIN_FRACTION, 0.3.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();

        let total_gain_w = 200.0;
        let expected_radiant = total_gain_w * 0.3;
        let expected_convective = total_gain_w * 1.0 - expected_radiant;
        assert!(
            (ports.thermal[0].sensible_gain_w - expected_convective).abs() < 1e-9,
            "convective sensible should be {:.3}, got {:.3}",
            expected_convective,
            ports.thermal[0].sensible_gain_w
        );
        assert!(
            (ports.thermal[0].radiant_gain_w - expected_radiant).abs() < 1e-9,
            "radiant gain should be {:.3}, got {:.3}",
            expected_radiant,
            ports.thermal[0].radiant_gain_w
        );
    }

    // --- Type-specific ZIP coefficient default tests (T-0006) ---

    #[test]
    fn zip_sidecar_overrides_type_specific_default() {
        let mut config = config_with_extras(
            "s",
            "Lighting",
            &[2.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        config.zip = Some(real_only_zip(0.3, 0.3, 0.4));
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        env.grid.voltage_pu = 0.95;
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots {
            thermal: vec![hares_types::ThermalAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        };
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        let expected_multiplier = 0.3 * 0.95_f64.powi(2) + 0.3 * 0.95 + 0.4;
        let expected_w = 2000.0 * expected_multiplier;
        assert!(
            (ports.electrical.net_active_w() - expected_w).abs() < 10.0,
            "sidecar zp=0.3,ip=0.3,pp=0.4 should override type-specific Lighting defaults"
        );
        assert_eq!(eq.zip.zp, 0.3);
        assert_eq!(eq.zip.ip, 0.3);
        assert_eq!(eq.zip.pp, 0.4);
    }

    #[test]
    fn unrecognized_class_falls_back_to_zip_default() {
        let config = config_with_schedule("s", "Custom Bench Load", &[1.0]);
        let eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        assert_eq!(eq.zip, ResolvedZip::governing(ZipLoad::constant_power()));
    }

    #[test]
    fn type_specific_zip_produces_voltage_dependent_load() {
        // Lighting defaults: z=0.54, i=0.5, p_coeff=-0.04, pf=1.0
        // At 0.9 pu: multiplier = 0.54*0.81 + 0.5*0.9 + (-0.04) = 0.8474
        // Default (unrecognized class): multiplier = 0*0.81 + 0*0.9 + 1.0 = 1.0
        let lighting_config = config_with_schedule("s", "Lighting", &[1.0]);
        let mut lighting_eq = ScheduledLoad::new(
            lighting_config.clone(),
            hares_types::EndUse::LIGHTING,
            "Lighting",
        );
        let mut env = base_env();
        lighting_eq.init(&lighting_config, &env).unwrap();

        let tv_config = config_with_schedule("s", "Custom Bench Load", &[1.0]);
        let mut tv_eq = ScheduledLoad::new(
            tv_config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        // Requires explicit sensible gain fraction
        let tv_config_full = config_with_extras(
            "s",
            "Custom Bench Load",
            &[1.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        tv_eq.init(&tv_config_full, &env).unwrap();

        // At 1.0 pu both produce 1.0 kW (ZIP multiplier = 1.0)
        let mut ports_lighting = PortSlots::default();
        let mut ports_tv = PortSlots::default();
        lighting_eq
            .step(&env, Duration::from_secs(900), &mut ports_lighting)
            .unwrap();
        tv_eq
            .step(&env, Duration::from_secs(900), &mut ports_tv)
            .unwrap();
        assert!(
            (ports_lighting.electrical.net_active_w() - 1000.0).abs() < 10.0,
            "at nominal voltage Lighting ZIP multiplier should equal 1.0"
        );
        assert!(
            (ports_tv.electrical.net_active_w() - 1000.0).abs() < 10.0,
            "at nominal voltage the constant-power default should produce 1.0 kW"
        );

        // At 0.9 pu: Lighting produces less (voltage-sensitive), TV stays the same
        env.grid.voltage_pu = 0.9;
        ports_lighting.zero();
        ports_tv.zero();
        lighting_eq
            .step(&env, Duration::from_secs(900), &mut ports_lighting)
            .unwrap();
        tv_eq
            .step(&env, Duration::from_secs(900), &mut ports_tv)
            .unwrap();

        let lighting_w = ports_lighting.electrical.net_active_w();
        let tv_w = ports_tv.electrical.net_active_w();
        let expected_lighting_mult = 0.54 * 0.9_f64.powi(2) + 0.5 * 0.9 - 0.04;
        assert!(
            (lighting_w - 1000.0 * expected_lighting_mult).abs() < 10.0,
            "Lighting at 0.9 pu: expected {}, got {lighting_w}",
            1000.0 * expected_lighting_mult
        );
        assert!(
            (tv_w - 1000.0).abs() < 10.0,
            "constant-power default at 0.9 pu: should still be 1.0 kW, got {tv_w}"
        );
        assert!(
            lighting_w < tv_w,
            "Lighting (voltage-sensitive) should draw less than TV (constant-power) at reduced voltage"
        );
    }

    #[test]
    fn lighting_zip_produces_reactive_power_at_nominal_voltage() {
        // Lighting with type-specific defaults: pf=1.0, zq=0.46, iq=0.51, pq=0.03
        // At 1.0 pu: reactive_base = 0.46+0.51+0.03 = 1.0
        // pf=1.0 → tan(acos(1.0)) = 0.0 → reactive power must be zero.
        let config = config_with_schedule("s", "Lighting", &[2.0]);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let env = base_env();
        eq.init(&config, &env).unwrap();

        let mut ports = PortSlots::default();
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.electrical.net_active_w() - 2000.0).abs() < 10.0);
        assert!(
            ports.electrical.reactive_power_var.abs() < 1e-12,
            "Lighting with pf=1.0 should produce zero reactive power, got {}",
            ports.electrical.reactive_power_var
        );
    }

    /// An equipment configured on a non-main bus declares that bus, gates on
    /// that bus's energization (never on MAIN's), and writes its electrical
    /// contribution to that bus. The declaration, the gate, and the port
    /// write all read one bus id, so a mis-wired equipment cannot run on a
    /// dead bus or deposit on the wrong one.
    #[test]
    fn electrical_bus_id_wires_declaration_gating_and_contribution() {
        let mut config = config_with_schedule("s", "Lighting", &[2.0]);
        config.electrical_bus_id = hares_types::BusId(1);
        let mut eq = ScheduledLoad::new(config.clone(), hares_types::EndUse::LIGHTING, "Lighting");
        let mut env = base_env();
        eq.init(&config, &env).unwrap();
        assert!(
            eq.ports()
                .contains(&hares_types::PortDeclaration::electrical_on_bus(
                    hares_types::BusId(1)
                )),
            "the configured bus must reach the electrical declaration"
        );
        assert_eq!(eq.electrical_bus_id(), hares_types::BusId(1));

        // Utility out, MAIN dead, the sub-bus islanded: the load runs on its
        // own bus and deposits there, not on the dead main bus.
        env.grid.voltage_pu = 0.0;
        env.grid.island_bus_voltage_pu = None;
        env.grid.set_sub_bus(hares_types::SubBusGridState::islanded(
            hares_types::BusId(1),
            1.0,
        ));
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.load_power_w, 0.0,
            "the dead MAIN bus receives nothing"
        );
        assert!(
            ports
                .electrical_on_bus(hares_types::BusId(1))
                .unwrap()
                .load_power_w
                > 0.0,
            "the islanded sub-bus carries the load"
        );

        // Sub-bus isolated and dead while MAIN is live: the load drops to
        // zero despite the live utility bus.
        let mut dead_sub = hares_types::SubBusGridState::new(hares_types::BusId(1));
        dead_sub.isolated_from_main = true;
        let mut env = base_env();
        env.grid.set_sub_bus(dead_sub);
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical_totals().net_active_w(),
            0.0,
            "a dead sub-bus drops the load even with a live MAIN bus"
        );
    }
    fn dual_carrier_config() -> EquipmentConfig {
        config_with_extras(
            "controlled",
            "Custom Bench Load",
            &[1.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 500.0.into()),
            ],
        )
    }

    fn draw_with_controls(
        config: &EquipmentConfig,
        multiplier: Option<f64>,
        fraction: Option<f64>,
    ) -> (f64, f64) {
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        let env = base_env();
        eq.init(config, &env).unwrap();
        if let Some(m) = multiplier {
            eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: m })
                .unwrap();
        }
        if let Some(f) = fraction {
            eq.apply_control(&ControlSignal::LoadFraction { fraction: f })
                .unwrap();
        }
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        (
            ports.electrical.net_active_w(),
            ports.fuel.get(FuelType::Gas),
        )
    }

    #[test]
    fn runtime_usage_multiplier_scales_carriers_orthogonally_to_load_fraction() {
        let config = dual_carrier_config();
        let baseline = draw_with_controls(&config, None, None);
        let explicit_one = draw_with_controls(&config, Some(1.0), None);
        assert_eq!(
            baseline.0.to_bits(),
            explicit_one.0.to_bits(),
            "multiplier 1.0 must pass the electric draw through bit-identically"
        );
        assert_eq!(
            baseline.1.to_bits(),
            explicit_one.1.to_bits(),
            "multiplier 1.0 must pass the gas draw through bit-identically"
        );

        let zero = draw_with_controls(&config, Some(0.0), None);
        assert_eq!(zero, (0.0, 0.0));
        let half = draw_with_controls(&config, Some(0.5), None);
        assert_eq!(half, (500.0, 250.0));
        let double = draw_with_controls(&config, Some(2.0), None);
        assert_eq!(double, (2000.0, 1000.0));

        // Orthogonal scaling: runtime multiplier and LoadFraction multiply
        // once each, never one another.
        let double_half = draw_with_controls(&config, Some(2.0), Some(0.5));
        assert_eq!(double_half, (1000.0, 500.0));
        let half_half = draw_with_controls(&config, Some(0.5), Some(0.5));
        assert_eq!(half_half, (250.0, 125.0));
        let zero_half = draw_with_controls(&config, Some(0.0), Some(0.5));
        assert_eq!(zero_half, (0.0, 0.0));
    }

    #[test]
    fn runtime_usage_multiplier_leaves_power_setpoint_and_resolved_parameters_untouched() {
        let config = config_with_extras(
            "setpoint_controlled",
            "Custom Bench Load",
            &[1.0],
            &[
                (crate::config::KEY_USAGE_MULTIPLIER, 3.0.into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
            ],
        );
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        let env = base_env();
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        assert_eq!(
            eq.resolved_parameters()[0].value,
            3.0,
            "the configured usage_multiplier read-back stays immutable"
        );

        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert!((ports.electrical.net_active_w() - 6000.0).abs() < 1e-9);

        eq.apply_control(&ControlSignal::PowerSetpoint {
            active_power_w: 750.0,
            reactive_power_var: None,
            min_soc: None,
            max_soc: None,
        })
        .unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());
        eq.step(&env, Duration::from_secs(900), &mut ports).unwrap();
        assert_eq!(
            ports.electrical.net_active_w(),
            750.0,
            "PowerSetpoint commands absolute watts outside both multipliers"
        );
    }

    #[test]
    fn scheduled_load_advertises_usage_multiplier_and_group_classification() {
        let config = config_with_schedule("grouped", "Custom Bench Load", &[0.0]);
        let capability = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Custom Bench Load",
        );
        assert!(
            capability
                .descriptor()
                .control_capabilities
                .contains(hares_types::ControlCapabilities::USAGE_MULTIPLIER)
        );
        assert_eq!(
            capability.usage_group(),
            Some(hares_types::UsageGroup::PlugLoads)
        );
        for end_use in [
            hares_types::EndUse::REFRIGERATION,
            hares_types::EndUse::COOKING,
            hares_types::EndUse::LAUNDRY,
            hares_types::EndUse::DISHWASHER,
        ] {
            let load = ScheduledLoad::new(config.clone(), end_use.clone(), "Custom Bench Load");
            assert_eq!(
                load.usage_group(),
                Some(hares_types::UsageGroup::Appliances),
                "end use {end_use:?} is an appliance group member"
            );
        }
        for end_use in [hares_types::EndUse::LIGHTING, hares_types::EndUse::OTHER] {
            let load = ScheduledLoad::new(config.clone(), end_use.clone(), "Custom Bench Load");
            assert_eq!(load.usage_group(), None, "end use {end_use:?} is ungrouped");
        }
    }

    #[test]
    fn runtime_usage_multiplier_latches_persists_and_resets_only_on_init() {
        let config = dual_carrier_config();
        let env = base_env();
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Controlled",
        );
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();

        // Persistent across no-action steps.
        assert_eq!(step_w(&mut eq, &env), 2000.0);
        assert_eq!(step_w(&mut eq, &env), 2000.0);

        // Persistent across stochastic reset.
        eq.reset_stochastic_state();
        assert_eq!(step_w(&mut eq, &env), 2000.0);

        // Persisted in checkpoint version 3.
        assert_eq!(ScheduledLoad::checkpoint_version(), 3);
        let blob = eq.save_state().unwrap();
        let mut restored = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Controlled",
        );
        restored.init(&config, &env).unwrap();
        restored.load_state(&blob).unwrap();
        assert_eq!(step_w(&mut restored, &env), 2000.0);

        // Full init resets the runtime latch to 1.0.
        eq.init(&config, &env).unwrap();
        assert_eq!(step_w(&mut eq, &env), 1000.0);
    }

    #[test]
    fn runtime_usage_multiplier_canonicalizes_negative_zero_in_checkpoints() {
        let config = dual_carrier_config();
        let env = base_env();
        let build = || {
            let mut eq = ScheduledLoad::new(
                config.clone(),
                hares_types::EndUse::PLUG_LOADS,
                "Controlled",
            );
            eq.init(&config, &env).unwrap();
            eq
        };
        let mut plus = build();
        plus.apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        let mut minus = build();
        minus
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: -0.0 })
            .unwrap();
        assert_eq!(
            plus.save_state().unwrap(),
            minus.save_state().unwrap(),
            "latched -0.0 must serialize identically to +0.0"
        );
    }

    #[test]
    fn runtime_usage_multiplier_load_state_clears_transient_power_setpoint() {
        let config = dual_carrier_config();
        let env = base_env();
        let mut source = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Controlled",
        );
        source.init(&config, &env).unwrap();
        source
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        let blob = source.save_state().unwrap();

        let mut target = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::PLUG_LOADS,
            "Controlled",
        );
        target.init(&config, &env).unwrap();
        target
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        target
            .apply_control(&ControlSignal::PowerSetpoint {
                active_power_w: 750.0,
                reactive_power_var: None,
                min_soc: None,
                max_soc: None,
            })
            .unwrap();
        target.load_state(&blob).unwrap();
        assert_eq!(
            step_w(&mut target, &env),
            2000.0,
            "load_state must discard the pre-existing transient PowerSetpoint"
        );
    }

    #[test]
    fn runtime_usage_multiplier_zero_preserves_stochastic_schedule_cadence() {
        let config = config_with_extras(
            "cadence",
            "Custom Bench Load",
            &[0.0],
            &[(KEY_SENSIBLE_GAIN_FRACTION, 0.0.into())],
        );
        let env = base_env();
        let source = || ScheduleSource::Stochastic {
            kind: hares_types::DistributionKind::Uniform {
                low: 5.0,
                high: 15.0,
            },
            seed: [17_u8; 32],
            draw_count: 0,
            rng: ChaCha8Rng::from_seed([17_u8; 32]),
            clamp_min: None,
            clamp_max: None,
        };
        let build = || {
            let mut eq =
                ScheduledLoad::new(config.clone(), hares_types::EndUse::PLUG_LOADS, "Cadence");
            eq.init(&config, &env).unwrap();
            eq.power_source = source();
            eq
        };

        let mut zeroed = build();
        zeroed
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        assert_eq!(step_w(&mut zeroed, &env), 0.0);
        let checkpoint = zeroed.save_state().unwrap();

        let mut restored = build();
        restored.load_state(&checkpoint).unwrap();
        restored
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 1.0 })
            .unwrap();
        let restored_next = step_w(&mut restored, &env);

        let mut reference = build();
        let first = step_w(&mut reference, &env);
        let second = step_w(&mut reference, &env);
        assert_ne!(
            first, second,
            "the fixture must distinguish consecutive draws"
        );
        assert_eq!(
            restored_next, second,
            "a zero runtime multiplier must still advance the schedule draw cadence"
        );

        let mut corrupt = build();
        corrupt
            .apply_control(&ControlSignal::UsageMultiplier { multiplier: 0.0 })
            .unwrap();
        corrupt.power_source = ScheduleSource::Constant(f64::NAN);
        let mut ports = PortSlots::from_declarations(corrupt.ports());
        assert!(
            corrupt
                .step(&env, Duration::from_secs(900), &mut ports)
                .is_err(),
            "a zero runtime multiplier must not launder a corrupt schedule value"
        );
    }

    #[test]
    fn runtime_usage_multiplier_expected_mean_and_overflow_fail_closed() {
        let config = config_with_schedule("mean", "Custom Bench Load", &[1.0]);
        let env = base_env();
        let build = |multiplier: f64| {
            let mut eq =
                ScheduledLoad::new(config.clone(), hares_types::EndUse::PLUG_LOADS, "Mean");
            eq.init(&config, &env).unwrap();
            eq.apply_control(&ControlSignal::UsageMultiplier { multiplier })
                .unwrap();
            eq
        };

        let zero = build(0.0);
        assert_eq!(
            zero.expected_mean_power_w(),
            Some(crate::ExpectedMeanPower::W(0.0))
        );
        let doubled = build(2.0);
        assert_eq!(
            doubled.expected_mean_power_w(),
            Some(crate::ExpectedMeanPower::W(2000.0))
        );
        let one = build(1.0);
        assert_eq!(
            one.expected_mean_power_w(),
            Some(crate::ExpectedMeanPower::W(1000.0))
        );
        let overflow = build(f64::MAX);
        assert_eq!(
            overflow.expected_mean_power_w(),
            None,
            "an overflowing runtime multiplier must not publish an invalid mean"
        );

        let mut overflow = overflow;
        let mut ports = PortSlots::from_declarations(overflow.ports());
        assert!(
            overflow
                .step(&env, Duration::from_secs(900), &mut ports)
                .is_err(),
            "an overflowing runtime multiplier must reject the step"
        );
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.fuel.get(FuelType::Gas), 0.0);

        // The gas path rejects overflow before any electric or fuel port write.
        let gas_config = config_with_extras(
            "gas_overflow",
            "Custom Bench Load",
            &[0.0],
            &[
                (KEY_SENSIBLE_GAIN_FRACTION, 0.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, 1000.0.into()),
            ],
        );
        let mut gas = ScheduledLoad::new(
            gas_config.clone(),
            hares_types::EndUse::COOKING,
            "Custom Bench Load",
        );
        gas.init(&gas_config, &env).unwrap();
        gas.apply_control(&ControlSignal::UsageMultiplier {
            multiplier: f64::MAX,
        })
        .unwrap();
        let mut ports = PortSlots::from_declarations(gas.ports());
        assert!(
            gas.step(&env, Duration::from_secs(900), &mut ports)
                .is_err(),
            "gas overflow must reject the step"
        );
        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.fuel.get(FuelType::Gas), 0.0);
    }

    #[test]
    fn dual_carrier_gain_overflow_rejects_step_before_any_port_write() {
        let config = config_with_extras(
            "dual_gain_overflow",
            "Custom Bench Load",
            &[0.0],
            &[
                (KEY_POWER_CONSTANT_W, (f64::MAX / 2.0).into()),
                (KEY_SENSIBLE_GAIN_FRACTION, 1.0.into()),
                (KEY_GAS_SCHEDULE_SOURCE, "constant".into()),
                (KEY_GAS_CONSTANT, (f64::MAX / 2.0).into()),
            ],
        );
        let env = base_env();
        let mut eq = ScheduledLoad::new(
            config.clone(),
            hares_types::EndUse::COOKING,
            "Custom Bench Load",
        );
        eq.init(&config, &env).unwrap();
        eq.apply_control(&ControlSignal::UsageMultiplier { multiplier: 2.0 })
            .unwrap();
        let mut ports = PortSlots::from_declarations(eq.ports());

        let err = eq
            .step(&env, Duration::from_secs(900), &mut ports)
            .expect_err("the combined electric and gas gain must not overflow");
        assert!(
            matches!(err, hares_types::HaresError::Simulation(_)),
            "combined gain overflow must be a simulation error, got: {err}"
        );

        assert_eq!(ports.electrical.net_active_w(), 0.0);
        assert_eq!(ports.fuel.get(FuelType::Gas), 0.0);
        assert!(ports.thermal.iter().all(|slot| {
            slot.sensible_gain_w == 0.0
                && slot.radiant_gain_w == 0.0
                && slot.latent_gain_w == 0.0
                && slot.shortwave_gain_w == 0.0
        }));
    }
}
