//! Standalone dehumidifier model.

use std::borrow::Cow;
use std::time::Duration;

use hares_physics::biquadratic::BiquadraticCurve;
use hares_physics::biquadratic::biquadratic;
use hares_physics::biquadratic::cubic;
use hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;
use hares_types::{
    BusAvailability, ControlCapabilities, ControlSignal, CoreCapabilities, CoreFlows, CoreOutput,
    CorePerformance, CoreState, ElectricPower, EndUse, EnvironmentState, EquipmentDescriptor,
    EquipmentId, ExecutionStage, FuelType, HaresError, OperatingMode, PortContribution,
    PortDeclaration, PortSlots, Telemetry, TelemetryField, TelemetrySlotCache, ThermalCategory,
    ZoneId,
};
use serde::{Deserialize, Serialize};

use hares_types::telemetry_keys as tk;

use crate::{Equipment, EquipmentConfig, EquipmentRegistry, load_versioned, try_save_versioned};

use super::ac_config::{DehumidifierConfig, DehumidifierType};
use super::dehumidifier_defaults::{
    DEFAULT_CURVE_DB_BOUNDS_C, DEFAULT_CURVE_RH_BOUNDS, DEFAULT_ENERGY_FACTOR_CURVE,
    DEFAULT_MAX_OPERATING_TEMP_C, DEFAULT_MIN_OPERATING_TEMP_C, DEFAULT_PLF_CURVE_COEFFS,
    DEFAULT_PLF_MAX, DEFAULT_PLF_MIN, DEFAULT_WATER_REMOVAL_CURVE, IEF_PORTABLE_RATING_DB_C,
    IEF_WHOLE_HOME_RATING_DB_C, RATED_RH,
};
use super::helpers::{resolve_served_zone, served_zone_ports};
use crate::config::{constructor_equipment_id, constructor_zone_id, equipment_id_from_config};

// Water density assumed as 1.0 kg/L (constant approximation).
// EnergyPlus ZoneDehumidifier.cc:723 uses RhoH2O(max(InletAirTemp - 11.0, 1.0)),
// a temperature-dependent water density. At 15.7 C that function returns
// 998.951388651686 kg/m^3 = 0.998951388652 kg/L (0.104861134831% below
// 1.0 kg/L, per Psychrometrics.hh:1635-1650). The constant 1.0 kg/L is within
// 0.105% of that density and within engineering tolerance for residential
// simulation.
const KG_PER_LITER_WATER: f64 = 1.0;
const HOURS_PER_DAY: f64 = 24.0;
const MINUTES_PER_HOUR: f64 = 60.0;
const SECONDS_PER_MINUTE: f64 = 60.0;
const SECONDS_PER_HOUR: f64 = MINUTES_PER_HOUR * SECONDS_PER_MINUTE;
const SECONDS_PER_DAY: f64 = HOURS_PER_DAY * SECONDS_PER_HOUR;
const DEFAULT_RATED_WATER_REMOVAL_L_DAY: f64 = 30.0;
const DEFAULT_TARGET_RH_FRACTION: f64 = 0.50;
// Engineering choice: 2.5% total deadband (±1.25% half-width) is a common
// residential dehumidifier hysteresis specification. No primary standard (ASHRAE
// HoF, AHAM DH-1, or EnergyPlus) prescribes a specific default RH deadband value
// for standalone dehumidifiers. This value is set below the typical 3-5%
// factory-set range to prioritise tighter humidity control over cycle duration.
// If a standards-mandated default is identified, that value should replace this.
const DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION: f64 = 0.0125;
const RH_MIN_FRACTION: f64 = 0.0;
const RH_MAX_FRACTION: f64 = 1.0;
const WATTS_PER_KILOWATT_HOUR: f64 = 3_600_000.0;
// Identity curve for the pre-init state, before `init` installs the default
// Winkler curves; `init` always runs before the first step.
const PRE_INIT_IDENTITY_CURVE: [f64; 6] = [1.0, 0.0, 0.0, 0.0, 0.0, 0.0];

const KEY_MIN_RH: &str = "min_rh";
const KEY_MAX_RH: &str = "max_rh";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DehumidifierState {
    is_on: bool,
    accumulated_water_removal_l: f64,
    target_rh: f64,
    min_rh: f64,
    max_rh: f64,
    mode_override: Option<OperatingMode>,
}

/// Slot caches for [`Dehumidifier`]'s hot-loop telemetry writes, so a
/// steady-state step resolves each dense slot without hashing its key. A
/// schema change (re-init or restore) refreshes a cache in place.
#[derive(Debug, Default)]
struct DehumidifierTelemetryCaches {
    water_removal_l_day: TelemetrySlotCache,
    electric_power_w: TelemetrySlotCache,
    electric_kw: TelemetrySlotCache,
    latent_removal_w: TelemetrySlotCache,
    sensible_gain_w: TelemetrySlotCache,
    moisture_mass_flow_kg_s: TelemetrySlotCache,
    target_rh: TelemetrySlotCache,
    min_rh: TelemetrySlotCache,
    max_rh: TelemetrySlotCache,
    is_on: TelemetrySlotCache,
    part_load_ratio: TelemetrySlotCache,
    part_load_factor: TelemetrySlotCache,
    runtime_fraction: TelemetrySlotCache,
    parasitic_electric_w: TelemetrySlotCache,
    reactive_power_kvar: TelemetrySlotCache,
    temperature_lockout: TelemetrySlotCache,
    inlet_air_temp_c: TelemetrySlotCache,
}

#[derive(Clone, Copy, Debug)]
struct PerformanceSnapshot {
    water_removal_l_day: f64,
    electric_power_w: f64,
    latent_removal_w: f64,
    sensible_gain_w: f64,
    plr: f64,
    plf: f64,
    rtf: f64,
    /// Actual off-cycle parasitic electric draw [W] this step, already
    /// scaled by the off-cycle fraction. EnergyPlus ZoneDehumidifier.cc:901:
    /// OffCycleParasiticElecPower = (1 - RunTimeFraction) * OffCycleParasiticLoad.
    /// Carried on the snapshot (not read from config) so the grid-outage gate
    /// in `step()` zeroes it alongside `electric_power_w` - telemetry and port
    /// contribution must never diverge.
    parasitic_electric_w: f64,
    /// The step's reference-voltage draw [W]: the on-cycle share at the
    /// reference voltage plus the parasitic share, the two components'
    /// pre-scaling sum. The premise aggregate divides the metered draw by
    /// it to answer the assembled response (the on-cycle share evaluates
    /// the unit row, the parasitic share does not), so the grid-outage gate
    /// zeroes it with the metered draw.
    nominal_electric_w: f64,
}

pub struct Dehumidifier {
    descriptor: EquipmentDescriptor,
    ports: Vec<PortDeclaration>,
    telemetry: Telemetry,
    core_output: CoreOutput,
    /// Zone the unit runs in. `None` between construction and `init` when the
    /// config carries no `zone_id`; `init` always runs before the first step
    /// and rejects that state, so every step sees a resolved zone.
    zone_id: Option<ZoneId>,
    operating_mode: OperatingMode,
    is_on: bool,
    mode_override: Option<OperatingMode>,
    rated_water_removal_l_day: f64,
    rated_energy_factor_l_kwh: f64,
    fraction_load_served: f64,
    target_rh: f64,
    min_rh: f64,
    max_rh: f64,
    water_removal_curve: BiquadraticCurve,
    energy_factor_curve: BiquadraticCurve,
    accumulated_water_removal_l: f64,
    /// Whether the one-shot warning for a finite non-positive curve shutoff
    /// has fired since the last `init` or `load_state`. Transient diagnostic
    /// state, never serialized in [`DehumidifierState`].
    nonpositive_curve_warned: bool,
    /// Cubic part-load curve coefficients [C0, C1, C2, C3] mapping PLR → PLF.
    part_load_curve_coeffs: [f64; 4],
    /// Lower clamp for PLF (part-load factor).
    plf_min: f64,
    /// Off-cycle parasitic electric load [W].
    ///
    /// When the unit is off, this constant load (standby electronics, controls,
    /// crankcase heater) is drawn continuously. EnergyPlus
    /// `ZoneDehumidifier.hh:93` accepts `OffCycleParasiticLoad` as user input
    /// and applies it to the off-cycle portion of each timestep
    /// (`ZoneDehumidifier.cc:852, 880-886`).
    ///
    /// When `is_on == true`, the on-cycle rated power (via energy factor) already
    /// includes the parasitic implicitly; the parasitic is only applied to the
    /// off-cycle fraction `(1 - RTF)` to avoid double-counting.
    off_cycle_parasitic_load_w: Option<f64>,
    /// Minimum inlet air dry-bulb temperature for compressor operation [°C].
    ///
    /// Below this temperature the unit is locked out to prevent evaporator
    /// freeze-up. `None` disables the low-temperature lockout.
    min_operating_temp_c: Option<f64>,
    /// Maximum inlet air dry-bulb temperature for compressor operation [°C].
    ///
    /// Above this temperature the unit is locked out for compressor thermal
    /// protection. `None` disables the high-temperature lockout.
    max_operating_temp_c: Option<f64>,
    /// The class ZIP row (resolved via `crate::config::resolve_reactive_zip`):
    /// compressor pf 0.96 on the total electric draw, whose real polynomial
    /// scales the on-cycle draw at the bus voltage through the recorded
    /// deep-sag form (as fitted: the recorded Hajagos & Danai row); Q comes
    /// from `ZipLoad::reactive_var`.
    zip: hares_physics::zip::ResolvedZip,
    /// Memo of `zip.pf`'s tangent, refreshed when `zip` is (re)assigned.
    zip_pf_cache: hares_physics::zip::PowerFactorCache,
    /// The moment's nominal electric draw of the most recent step (W, the
    /// on-cycle share at the reference voltage plus the off-cycle parasitic
    /// share): the premise aggregate's weight for this unit, which
    /// un-scales the stepped draw through the assembled response it
    /// reports. `None` when the step drew nothing.
    last_nominal_draw_w: Option<f64>,
    telemetry_caches: DehumidifierTelemetryCaches,
}

impl Dehumidifier {
    #[must_use]
    pub fn new(config: EquipmentConfig) -> Self {
        let zone = constructor_zone_id(&config);
        Self {
            descriptor: EquipmentDescriptor {
                id: EquipmentId(constructor_equipment_id(&config)),
                name: config.name,
                end_use: EndUse::DEHUMIDIFIER,
                equipment_type: Cow::Borrowed("Dehumidifier"),
                zone,
                fuel: FuelType::Electric,
                stage: ExecutionStage::Thermal,
                control_capabilities: ControlCapabilities::HUMIDITY_SETPOINT
                    | ControlCapabilities::MODE_OVERRIDE,
                core_capabilities: CoreCapabilities::ELECTRIC
                    | CoreCapabilities::HAS_MODE
                    | CoreCapabilities::REACTIVE,
                telemetry_fields: telemetry_fields(),
                zone_type: None,
            },
            ports: served_zone_ports(&[PortDeclaration::electrical()], zone, true),
            telemetry: default_telemetry(),
            core_output: CoreOutput::default(),
            zone_id: zone,
            operating_mode: OperatingMode::Off,
            is_on: false,
            mode_override: None,
            rated_water_removal_l_day: DEFAULT_RATED_WATER_REMOVAL_L_DAY,
            rated_energy_factor_l_kwh: 1.8,
            fraction_load_served: 1.0,
            target_rh: DEFAULT_TARGET_RH_FRACTION,
            min_rh: DEFAULT_TARGET_RH_FRACTION - DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION,
            max_rh: DEFAULT_TARGET_RH_FRACTION + DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION,
            water_removal_curve: BiquadraticCurve {
                coeffs: PRE_INIT_IDENTITY_CURVE,
                x1_bounds: DEFAULT_CURVE_DB_BOUNDS_C,
                x2_bounds: DEFAULT_CURVE_RH_BOUNDS,
                warn_on_clamp: false,
                output_min: None,
                output_max: None,
            },
            energy_factor_curve: BiquadraticCurve {
                coeffs: PRE_INIT_IDENTITY_CURVE,
                x1_bounds: DEFAULT_CURVE_DB_BOUNDS_C,
                x2_bounds: DEFAULT_CURVE_RH_BOUNDS,
                warn_on_clamp: false,
                output_min: None,
                output_max: None,
            },
            accumulated_water_removal_l: 0.0,
            nonpositive_curve_warned: false,
            part_load_curve_coeffs: DEFAULT_PLF_CURVE_COEFFS,
            plf_min: DEFAULT_PLF_MIN,
            off_cycle_parasitic_load_w: None,
            min_operating_temp_c: Some(DEFAULT_MIN_OPERATING_TEMP_C),
            max_operating_temp_c: Some(DEFAULT_MAX_OPERATING_TEMP_C),
            zip: hares_physics::zip::ResolvedZip::reactive_only(
                hares_physics::zip::ZipLoad::constant_power(),
            ),
            zip_pf_cache: hares_physics::zip::PowerFactorCache::new(0.0),
            last_nominal_draw_w: None,
            telemetry_caches: DehumidifierTelemetryCaches::default(),
        }
    }

    fn update_is_on(&mut self, current_rh: f64) {
        let maybe_override = self.mode_override;
        self.is_on = match maybe_override {
            Some(OperatingMode::Off) | Some(OperatingMode::Standby) => false,
            Some(OperatingMode::Cooling) => true,
            Some(_) | None => {
                if self.is_on {
                    current_rh >= self.min_rh
                } else {
                    current_rh > self.max_rh
                }
            }
        };
        self.operating_mode = if self.is_on {
            OperatingMode::Cooling
        } else {
            OperatingMode::Off
        };
    }

    /// The off-cycle face of the unit: no moisture removed, no latent load,
    /// zero PLR and RTF, and the configured off-cycle parasitic draw preserved
    /// as both electric and sensible heat. Used whenever the unit is off and
    /// whenever a finite non-positive curve output or a zero served load forces
    /// the thermodynamic cutoff.
    fn inactive_snapshot(parasitic: f64) -> PerformanceSnapshot {
        PerformanceSnapshot {
            water_removal_l_day: 0.0,
            electric_power_w: parasitic,
            latent_removal_w: 0.0,
            sensible_gain_w: parasitic,
            plr: 0.0,
            plf: 1.0,
            rtf: 0.0,
            parasitic_electric_w: parasitic,
            // The parasitic draw is added outside the unit row's
            // voltage response, so the off-cycle moment's reference
            // draw is the parasitic itself (a flat response of 1.0).
            nominal_electric_w: parasitic,
        }
    }

    fn performance_snapshot(
        &mut self,
        zone_temp_c: f64,
        zone_rh: f64,
        bus_voltage_pu: f64,
    ) -> crate::Result<PerformanceSnapshot> {
        // Fail closed on a non-finite boundary input before any curve
        // evaluation, state change, or port write. A NaN or infinite zone
        // temperature, RH, or bus voltage would otherwise propagate into
        // telemetry, ports, and the checkpoint.
        for (check_name, value) in [
            ("dehumidifier_zone_temp_finite", zone_temp_c),
            ("dehumidifier_zone_rh_finite", zone_rh),
            ("dehumidifier_bus_voltage_finite", bus_voltage_pu),
        ] {
            if !value.is_finite() {
                return Err(HaresError::InvariantViolation {
                    check_name: check_name.to_string(),
                    value,
                    tolerance: 0.0,
                });
            }
        }

        let parasitic = self.off_cycle_parasitic_load_w.unwrap_or(0.0);
        if !self.is_on {
            return Ok(Self::inactive_snapshot(parasitic));
        }

        // ---- Raw curve evaluation ---------------------------------------
        // EnergyPlus ZoneDehumidifier.cc:710, 735, 748, 776 and
        // OpenStudio-HPXML hvac.rb:1564-1575 multiply the rated capacity and
        // energy factor directly by the raw biquadratic output; there is no
        // rated-point division.
        let wr_multiplier = self.water_removal_curve.evaluate(zone_temp_c, zone_rh);
        let ef_multiplier = self.energy_factor_curve.evaluate(zone_temp_c, zone_rh);
        if !wr_multiplier.is_finite() || !ef_multiplier.is_finite() {
            return Err(HaresError::InvariantViolation {
                check_name: "dehumidifier_curve_output_finite".to_string(),
                value: if wr_multiplier.is_finite() {
                    ef_multiplier
                } else {
                    wr_multiplier
                },
                tolerance: 0.0,
            });
        }

        // ---- Thermodynamic cutoff ---------------------------------------
        // EnergyPlus ZoneDehumidifier.cc:712-774 forces PLR = 0, RTF = 0,
        // latent = 0, and electric_on = 0 whenever the curve output is
        // non-positive (the unit cannot remove moisture at that state); HARES
        // applies the same shutoff when the config serves no load. The unit
        // returns to the off-cycle face without latching `is_on`, so the
        // humidistat hysteresis survives the cutoff. A finite non-positive
        // curve shutoff warns once per init so a mis-set condition is visible
        // without flooding the log every step.
        if wr_multiplier <= 0.0 || ef_multiplier <= 0.0 {
            if !self.nonpositive_curve_warned {
                self.nonpositive_curve_warned = true;
                tracing::warn!(
                    equipment = %self.descriptor.name,
                    temp_c = zone_temp_c,
                    rh = zone_rh,
                    wr_multiplier,
                    ef_multiplier,
                    "dehumidifier shut off: curve output non-positive (thermodynamic cutoff)"
                );
            }
            return Ok(Self::inactive_snapshot(parasitic));
        }
        if self.fraction_load_served <= 0.0 {
            return Ok(Self::inactive_snapshot(parasitic));
        }

        // ---- PLR: part-load ratio ---------------------------------------
        // EnergyPlus CalcZoneDehumidifier lines 726-731:
        //   PLR = max(0.0, min(1.0, -QZnDehumidReq / WaterRemovalMassRate))
        //
        // Under normal operation (no mode override) HARES approximates the
        // zone moisture load as proportional to the excess relative humidity
        // above the switch-off threshold, normalised by the deadband width.
        // When mode_override forces Cooling, the unit runs at full capacity
        // (PLR = 1.0) regardless of the current zone humidity.
        let plr = if matches!(self.mode_override, Some(OperatingMode::Cooling)) {
            1.0
        } else {
            let deadband_width = (self.max_rh - self.min_rh).max(1e-12);
            ((zone_rh - self.min_rh) / deadband_width).clamp(0.0, 1.0)
        };

        // ---- PLF: part-load factor (cycling efficiency) ------------------
        // EnergyPlus CalcZoneDehumidifier lines 763-767:
        //   PLF = PartLoadCurve->value(PLR)   if curve present
        //   PLF = 1.0                         otherwise (no degradation)
        //
        // HARES defaults to the OpenStudio-HPXML linear curve
        // [0.90, 0.10, 0, 0] (PLF = 0.90 + 0.10 PLR). Users can supply custom
        // coefficients via DehumidifierConfig::part_load_curve_coeffs.
        let plf_raw = cubic(&self.part_load_curve_coeffs, plr);

        // EnergyPlus CalcZoneDehumidifier lines 769-808: clamps PLF to
        // [0.7, 1.0] and then separately handles PLF < PLR by resetting
        // RTF to 1.0.  HARES deviates from that sequential strategy by
        // instead clamping PLF to [plf_min.max(plr), 1.0], guaranteeing
        // PLF >= PLR structurally so RTF <= 1.0 without a downstream branch.
        let plf = plf_raw.clamp(self.plf_min.max(plr), DEFAULT_PLF_MAX);

        // ---- RTF: runtime fraction --------------------------------------
        // EnergyPlus CalcZoneDehumidifier lines 810-831:
        //   if (PLF > 0.0 && PLF >= PLR) RunTimeFraction = PLR / PLF
        //   else                         RunTimeFraction = 1.0
        let rtf = if plf > 0.0 && plf >= plr {
            (plr / plf).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let water_removal_l_day =
            self.rated_water_removal_l_day * self.fraction_load_served * wr_multiplier;
        let energy_factor_l_kwh = self.rated_energy_factor_l_kwh * ef_multiplier;

        // EnergyPlus CalcZoneDehumidifier lines 850, 852: average electric power
        // is on-cycle power (ElectricPowerOnCycle, line 850) scaled by runtime
        // fraction (RTF) as part of the blend at line 852.
        // EnergyPlus CalcZoneDehumidifier line 855: latent (moisture) output
        // is scaled by PLR, not RTF, so the two scalars are independent.
        let water_removal_kg_s = water_removal_l_day * KG_PER_LITER_WATER / SECONDS_PER_DAY;
        let electric_power_w_on =
            water_removal_kg_s * WATTS_PER_KILOWATT_HOUR / energy_factor_l_kwh;
        // EnergyPlus CalcZoneDehumidifier lines 852, 880-886: off-cycle
        // parasitic load is applied to the off-cycle fraction (1 - RTF).
        // The on-cycle rated power (via energy factor) already includes
        // parasitic implicitly, so parasitic is only added to the off-cycle
        // portion to avoid double-counting.
        // The declared deep-sag response (docs/PHYSICS_DECISIONS.md, the
        // deep-sag entry): the on-cycle compressor draw evaluates the unit
        // row (the recorded Hajagos & Danai cooling row, as fitted) at the
        // ACTUAL bus voltage: its deep-sag elevation is the measured
        // static draw of the family. The moisture removal is the control's
        // PLR model (unchanged), so the unit's energy factor degrades at
        // deep sag and the sensible gain keeps the balance (the zone
        // receives every drawn watt).
        let electric_power_w =
            electric_power_w_on * rtf * self.zip.deep_sag_real_multiplier(bus_voltage_pu)
                + parasitic * (1.0 - rtf);
        let water_removal_kg_s_avg = water_removal_kg_s * plr;
        let latent_removal_w = water_removal_kg_s_avg * LATENT_HEAT_VAPORISATION_0C_J_KG;
        let sensible_gain_w = latent_removal_w + electric_power_w;

        Ok(PerformanceSnapshot {
            water_removal_l_day: water_removal_l_day * plr,
            electric_power_w,
            latent_removal_w,
            sensible_gain_w,
            plr,
            plf,
            rtf,
            // EnergyPlus ZoneDehumidifier.cc:901: the reported parasitic power
            // is the off-cycle fraction of the configured load, matching the
            // parasitic term already blended into electric_power_w above.
            parasitic_electric_w: parasitic * (1.0 - rtf),
            // The two components' pre-scaling draw: the on-cycle share at the
            // reference voltage plus the parasitic share the response never
            // scales.
            nominal_electric_w: electric_power_w_on * rtf + parasitic * (1.0 - rtf),
        })
    }

    fn write_step_telemetry(&mut self, snapshot: PerformanceSnapshot) {
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.water_removal_l_day,
            tk::WATER_REMOVAL_L_DAY,
            snapshot.water_removal_l_day,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_power_w,
            tk::ELECTRIC_POWER_W,
            snapshot.electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.electric_kw,
            tk::ELECTRIC_KW,
            snapshot.electric_power_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.latent_removal_w,
            tk::LATENT_REMOVAL_W,
            snapshot.latent_removal_w,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.sensible_gain_w,
            tk::SENSIBLE_GAIN_W,
            snapshot.sensible_gain_w,
        );
        let water_removal_kg_s =
            snapshot.water_removal_l_day * KG_PER_LITER_WATER / SECONDS_PER_DAY;
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.moisture_mass_flow_kg_s,
            tk::MOISTURE_MASS_FLOW_KG_S,
            -water_removal_kg_s,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.target_rh,
            tk::TARGET_RH,
            self.target_rh,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.min_rh,
            tk::MIN_RH,
            self.min_rh,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.max_rh,
            tk::MAX_RH,
            self.max_rh,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.is_on,
            tk::IS_ON,
            if self.is_on { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.part_load_ratio,
            tk::PART_LOAD_RATIO,
            snapshot.plr,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.part_load_factor,
            tk::PART_LOAD_FACTOR,
            snapshot.plf,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.runtime_fraction,
            tk::RUNTIME_FRACTION,
            snapshot.rtf,
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.parasitic_electric_w,
            tk::PARASITIC_ELECTRIC_W,
            snapshot.parasitic_electric_w,
        );
    }
}

impl Dehumidifier {
    fn init_from_typed(&mut self, config: &EquipmentConfig) -> crate::Result<()> {
        let cfg = config.require_typed::<DehumidifierConfig>("Dehumidifier")?;
        cfg.validate()?;

        self.rated_water_removal_l_day = cfg
            .capacity_liters_per_day
            .unwrap_or(DEFAULT_RATED_WATER_REMOVAL_L_DAY);

        // An explicit `energy_factor` takes precedence over an
        // `integrated_energy_factor`. An IEF-only rating is converted from its
        // 10 CFR 430 Appendix X1 test condition to the AHAM 80 F rated
        // condition with the raw Winkler curves, matching OpenStudio-HPXML's
        // `convert_dehumidifier_ief_to_ef`: the curve value at the IEF
        // condition divides the rated capacity (inverting the curve so a
        // later step at that condition recovers the stated capacity) and the
        // energy factor. A missing capacity keeps the unscaled 30 L/day
        // programmatic default. Off-cycle parasitic draw is not inferred from
        // IEF; the OpenStudio-HPXML composite-IEF approximation is recorded in
        // docs/PHYSICS_DECISIONS.md.
        match (cfg.energy_factor, cfg.integrated_energy_factor) {
            (Some(ef), _) => self.rated_energy_factor_l_kwh = ef,
            (None, Some(ief)) => {
                let dehumidifier_type = cfg.dehumidifier_type.ok_or_else(|| {
                    HaresError::Equipment(
                        "Dehumidifier: integrated_energy_factor requires dehumidifier_type \
                         (`portable` or `whole-home`) to convert per 10 CFR 430 Appendix X1"
                            .to_string(),
                    )
                })?;
                let ief_db_c = match dehumidifier_type {
                    DehumidifierType::Portable => IEF_PORTABLE_RATING_DB_C,
                    DehumidifierType::WholeHome => IEF_WHOLE_HOME_RATING_DB_C,
                };
                let wr_ief = biquadratic(&DEFAULT_WATER_REMOVAL_CURVE, ief_db_c, RATED_RH);
                let ef_ief = biquadratic(&DEFAULT_ENERGY_FACTOR_CURVE, ief_db_c, RATED_RH);
                if !wr_ief.is_finite() || !ef_ief.is_finite() || wr_ief <= 0.0 || ef_ief <= 0.0 {
                    return Err(HaresError::InvariantViolation {
                        check_name: "dehumidifier_ief_curve_divisor".to_string(),
                        value: if !wr_ief.is_finite() || wr_ief <= 0.0 {
                            wr_ief
                        } else {
                            ef_ief
                        },
                        tolerance: 0.0,
                    });
                }
                self.rated_energy_factor_l_kwh = ief / ef_ief;
                if let Some(cap) = cfg.capacity_liters_per_day {
                    self.rated_water_removal_l_day = cap / wr_ief;
                }
            }
            (None, None) => self.rated_energy_factor_l_kwh = 1.8,
        }

        self.fraction_load_served = cfg.fraction_served.unwrap_or(1.0).clamp(0.0, 1.0);

        self.part_load_curve_coeffs = cfg
            .part_load_curve_coeffs
            .unwrap_or(DEFAULT_PLF_CURVE_COEFFS);
        self.plf_min = cfg
            .plf_min
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(DEFAULT_PLF_MIN);

        self.off_cycle_parasitic_load_w = cfg.off_cycle_parasitic_load_w;

        // An omitted limit keeps the documented default; an explicit `null`
        // (`Some(None)`) disables the lockout on that side; a number overrides
        // it. Assigning the outer option directly would let every omitted
        // field disable the lockout instead of applying the default.
        self.min_operating_temp_c = cfg
            .min_operating_temp_c
            .unwrap_or(Some(DEFAULT_MIN_OPERATING_TEMP_C));
        self.max_operating_temp_c = cfg
            .max_operating_temp_c
            .unwrap_or(Some(DEFAULT_MAX_OPERATING_TEMP_C));

        let target_rh_raw = cfg.target_rh.unwrap_or(DEFAULT_TARGET_RH_FRACTION);
        self.target_rh = parse_rh_fraction(target_rh_raw, "target_rh")?;
        self.min_rh = (self.target_rh - DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION)
            .clamp(RH_MIN_FRACTION, RH_MAX_FRACTION);
        self.max_rh = (self.target_rh + DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION)
            .clamp(RH_MIN_FRACTION, RH_MAX_FRACTION);

        // Use the default OpenStudio-HPXML Winkler (2011) biquadratic curves
        // (crates/hares-equipment/src/hvac/dehumidifier_defaults.rs). The
        // runtime evaluates them raw, with no rated-point division. The
        // identity [1,0,0,0,0,0] is available as a last-resort fallback in
        // new() for the pre-init state.
        self.water_removal_curve = BiquadraticCurve {
            coeffs: DEFAULT_WATER_REMOVAL_CURVE,
            x1_bounds: DEFAULT_CURVE_DB_BOUNDS_C,
            x2_bounds: DEFAULT_CURVE_RH_BOUNDS,
            warn_on_clamp: false,
            output_min: None,
            output_max: None,
        };
        self.energy_factor_curve = BiquadraticCurve {
            coeffs: DEFAULT_ENERGY_FACTOR_CURVE,
            x1_bounds: DEFAULT_CURVE_DB_BOUNDS_C,
            x2_bounds: DEFAULT_CURVE_RH_BOUNDS,
            warn_on_clamp: false,
            output_min: None,
            output_max: None,
        };

        Ok(())
    }

    /// Check PLF/RTF part-load bounds.
    ///
    /// EnergyPlus CalcZoneDehumidifier lines 769-808 require
    /// `0.7 <= PLF <= 1.0` and `0 <= RTF <= 1`. Runs in every build profile:
    /// a part-load factor outside the bounds, or non-finite, is a physics
    /// violation, not a debug-only concern.
    fn check_part_load_bounds(&self, plf: f64, rtf: f64) -> crate::Result<()> {
        use hares_types::HaresError;
        if !plf.is_finite() {
            return Err(HaresError::InvariantViolation {
                check_name: "dehumidifier_plf_finite".to_string(),
                value: plf,
                tolerance: 0.0,
            });
        }
        if plf < self.plf_min || plf > 1.0 {
            return Err(HaresError::InvariantViolation {
                check_name: "dehumidifier_plf_bounds".to_string(),
                value: plf,
                tolerance: 0.0,
            });
        }
        if !(0.0..=1.0).contains(&rtf) {
            return Err(HaresError::InvariantViolation {
                check_name: "dehumidifier_rtf_bounds".to_string(),
                value: rtf,
                tolerance: 0.0,
            });
        }
        Ok(())
    }
}

impl Equipment for Dehumidifier {
    fn writes_only_declared_ports(&self) -> bool {
        true
    }

    fn descriptor(&self) -> &EquipmentDescriptor {
        &self.descriptor
    }

    fn resolved_parameters(&self) -> Vec<hares_types::ResolvedParameter> {
        vec![
            hares_types::ResolvedParameter::new(
                "rated_water_removal_l_day",
                self.rated_water_removal_l_day,
                hares_types::Unit::LitrePerDay,
            ),
            hares_types::ResolvedParameter::new(
                "rated_energy_factor_l_kwh",
                self.rated_energy_factor_l_kwh,
                hares_types::Unit::Dimensionless,
            ),
            hares_types::ResolvedParameter::new(
                "fraction_load_served",
                self.fraction_load_served,
                hares_types::Unit::Fraction,
            ),
        ]
    }

    fn rename(&mut self, name: String) {
        self.descriptor.name = name;
    }

    fn set_equipment_id(&mut self, id: EquipmentId) -> crate::Result<()> {
        crate::apply_identity_write(self.is_initialized(), &mut self.descriptor, id)
    }

    fn ports(&self) -> &[PortDeclaration] {
        &self.ports
    }

    fn init(&mut self, config: &EquipmentConfig, _env: &EnvironmentState) -> crate::Result<()> {
        // Preserve-when-absent, matching the water-heater and generator init
        // re-assignment sites: an absent `equipment_id` key must not clobber
        // the descriptor's existing (assembly-injected) identity back to the
        // unassigned sentinel.
        if let Some(id) = equipment_id_from_config(config)? {
            self.descriptor.id = EquipmentId(id);
        }
        // A dehumidifier conditions the dwelling's conditioned zone; one
        // with no zone has no air to dehumidify. `init` always runs before
        // the first step, so this gates every step.
        let zone = resolve_served_zone(config, self.zone_id)?;
        self.zone_id = Some(zone);
        self.descriptor.zone = Some(zone);
        self.ports = served_zone_ports(&[PortDeclaration::electrical()], Some(zone), true);

        self.init_from_typed(config)?;

        self.operating_mode = OperatingMode::Off;
        self.is_on = false;
        self.mode_override = None;
        self.accumulated_water_removal_l = 0.0;
        self.nonpositive_curve_warned = false;
        self.zip = crate::config::resolve_reactive_zip(config)?;
        self.zip_pf_cache = hares_physics::zip::PowerFactorCache::new(self.zip.pf);
        self.telemetry = default_telemetry();
        self.core_output = CoreOutput::default();
        self.write_step_telemetry(PerformanceSnapshot {
            water_removal_l_day: 0.0,
            electric_power_w: 0.0,
            latent_removal_w: 0.0,
            sensible_gain_w: 0.0,
            plr: 0.0,
            plf: 1.0,
            rtf: 0.0,
            parasitic_electric_w: 0.0,
            nominal_electric_w: 0.0,
        });
        crate::config::stamp_electrical_bus(&mut self.ports, config)?;
        Ok(())
    }

    /// A dehumidifier has no pre-solver preparation: its humidistat state is
    /// committed once per timestep by [`Self::update_control`] in the
    /// post-dispatch control pass, so an explicit no-op keeps the unit out of
    /// the Step 1c preparation work and preserves the direct-call hysteresis
    /// contract.
    fn prepare_control(&mut self, _env: &EnvironmentState) {}

    /// Pure Step 1c preview of the humidistat call: the exact mode-override
    /// and relative-humidity hysteresis predicate [`Self::update_control`]
    /// commits, evaluated from the unit's current `is_on` latch without
    /// mutating `is_on` or `operating_mode`.
    fn preview_hvac_call(&self, env: &EnvironmentState) -> bool {
        let zone = self
            .zone_id
            .and_then(|id| env.zones.iter().find(|z| z.id == id));
        let zone_rh = if let Some(zone_state) = zone {
            if !zone_state.temperature_c.is_finite() || !zone_state.humidity_ratio.is_finite() {
                return self.operating_mode == OperatingMode::Cooling;
            }
            let rh = hares_physics::psychrometrics::zone_relative_humidity(
                zone_state,
                env.weather.pressure_pa(),
            );
            if rh.is_nan() {
                return self.operating_mode == OperatingMode::Cooling;
            }
            Some(rh)
        } else {
            None
        };
        if !env
            .grid
            .bus_voltage_pu(self.electrical_bus_id())
            .is_finite()
        {
            return self.operating_mode == OperatingMode::Cooling;
        }
        if !env.grid.bus_energized(self.electrical_bus_id())
            || env.unavailable_periods.zeroes_dehumidifier()
        {
            return false;
        }
        let Some(zone_state) = zone else {
            return false;
        };
        let temp_c = zone_state.temperature_c;
        if self.min_operating_temp_c.is_some_and(|min| temp_c < min)
            || self.max_operating_temp_c.is_some_and(|max| temp_c > max)
        {
            return false;
        }
        let Some(raw_rh) = zone_rh else {
            return false;
        };
        let rh = raw_rh.clamp(RH_MIN_FRACTION, RH_MAX_FRACTION);
        match self.mode_override {
            Some(OperatingMode::Off) | Some(OperatingMode::Standby) => false,
            Some(OperatingMode::Cooling) => true,
            Some(_) | None => {
                if self.is_on {
                    rh >= self.min_rh
                } else {
                    rh > self.max_rh
                }
            }
        }
    }

    fn update_control(&mut self, env: &EnvironmentState) -> OperatingMode {
        let zone = self
            .zone_id
            .and_then(|id| env.zones.iter().find(|z| z.id == id));
        // Validate every zone input `step` rejects before any control branch
        // can commit state. The step returns the typed error; this pass leaves
        // the prior humidistat and mode untouched.
        let zone_rh = if let Some(zone_state) = zone {
            if !zone_state.temperature_c.is_finite() || !zone_state.humidity_ratio.is_finite() {
                return self.operating_mode;
            }
            let rh = hares_physics::psychrometrics::zone_relative_humidity(
                zone_state,
                env.weather.pressure_pa(),
            );
            if rh.is_nan() {
                return self.operating_mode;
            }
            Some(rh)
        } else {
            None
        };
        // The same transaction rule applies to a non-finite bus voltage.
        if !env
            .grid
            .bus_voltage_pu(self.electrical_bus_id())
            .is_finite()
        {
            return self.operating_mode;
        }
        // Grid outage: a de-energized bus removes the compressor/fan supply -
        // force off before humidistat control (WH precedent). Humidistat
        // hysteresis resumes once power returns. Islanded homes keep an
        // energized bus and are not affected. See docs/outage-behavior.md.
        if !env.grid.bus_energized(self.electrical_bus_id()) {
            self.is_on = false;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        // Unavailable period: an HPXML period whose table row zeroes the
        // dehumidifier (a `Power Outage`, row `dehumidifier` of
        // `unavailable_periods.csv`) stops the unit for the flagged step,
        // beside the outage gate: OpenStudio-HPXML zeroes the
        // dehumidifier's availability schedule through the period
        // (`resources/schedules.rb` `set_unavailable_periods`). The
        // humidistat setpoints are untouched and its control resumes once
        // the step passes.
        if env.unavailable_periods.zeroes_dehumidifier() {
            tracing::debug!(
                dehumidifier = %self.descriptor.name,
                "the step's unavailable periods zero the dehumidifier row: \
                 the unit is off for the step"
            );
            self.is_on = false;
            self.operating_mode = OperatingMode::Off;
            return OperatingMode::Off;
        }
        if let Some(zone_state) = zone {
            // Inlet air temperature operating limits per EnergyPlus
            // ZoneDehumidifier.cc:687-688: lock out the compressor when
            // the inlet air temperature is outside [MinInletAirTemp, MaxInletAirTemp].
            // Low-temperature lockout prevents evaporator freeze-up;
            // high-temperature lockout provides compressor thermal protection.
            let temp_locked_out = match (self.min_operating_temp_c, self.max_operating_temp_c) {
                (Some(min), _) if zone_state.temperature_c < min => {
                    #[cfg(feature = "observe")]
                    tracing::debug!(
                        equipment = %self.descriptor.name,
                        inlet_air_temp_c = zone_state.temperature_c,
                        min_operating_temp_c = min,
                        "dehumidifier locked out: inlet air temperature {:.1}°C below minimum {:.1}°C",
                        zone_state.temperature_c,
                        min,
                    );
                    true
                }
                (_, Some(max)) if zone_state.temperature_c > max => {
                    #[cfg(feature = "observe")]
                    tracing::debug!(
                        equipment = %self.descriptor.name,
                        inlet_air_temp_c = zone_state.temperature_c,
                        max_operating_temp_c = max,
                        "dehumidifier locked out: inlet air temperature {:.1}°C above maximum {:.1}°C",
                        zone_state.temperature_c,
                        max,
                    );
                    true
                }
                _ => false,
            };
            if temp_locked_out {
                self.is_on = false;
                self.operating_mode = OperatingMode::Off;
                return OperatingMode::Off;
            }
            if let Some(rh) = zone_rh {
                self.update_is_on(rh.clamp(RH_MIN_FRACTION, RH_MAX_FRACTION));
            }
        } else {
            self.is_on = false;
            self.operating_mode = OperatingMode::Off;
        }
        self.operating_mode
    }

    fn step(
        &mut self,
        env: &EnvironmentState,
        dt: Duration,
        ports: &mut PortSlots,
    ) -> std::result::Result<(), HaresError> {
        let zone_id = self.zone_id.ok_or_else(|| {
            HaresError::Equipment(format!(
                "{}: zone_id not resolved; HPXML parsing did not inject the conditioned zone",
                self.descriptor.name
            ))
        })?;
        let zone = env
            .zones
            .iter()
            .find(|z| z.id == zone_id)
            .ok_or_else(|| HaresError::Equipment(format!("zone {} not found", zone_id.0)))?;

        // The RH accessor normalizes a NaN humidity ratio to its minimum
        // before the curve guard runs, so reject the stored input itself.
        if !zone.humidity_ratio.is_finite() {
            return Err(HaresError::InvariantViolation {
                check_name: "dehumidifier_zone_rh_finite".to_string(),
                value: zone.humidity_ratio,
                tolerance: 0.0,
            });
        }
        let pressure_pa = env.weather.pressure_pa();
        let rh = hares_physics::psychrometrics::zone_relative_humidity(zone, pressure_pa);
        let raw = self.performance_snapshot(
            zone.temperature_c,
            rh.clamp(RH_MIN_FRACTION, RH_MAX_FRACTION),
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        )?;
        // Grid outage guard: off-cycle parasitic load (standby electronics,
        // controls, crankcase heater) must not be drawn from a de-energized
        // bus - matches the tankless.rs (lines 455-459), resistance.rs
        // (lines 488-491), and heat_pump_wh.rs (lines 784-790) precedent.
        // update_control normally forces is_on=false when the bus is
        // de-energized or an unavailable period zeroes the dehumidifier; using
        // inactive_snapshot(0.0) also zeroes water removal, latent load, PLR,
        // and RTF if step() is invoked directly without update_control.
        let snapshot = if !env.grid.bus_energized(self.electrical_bus_id())
            || env.unavailable_periods.zeroes_dehumidifier()
        {
            Self::inactive_snapshot(0.0)
        } else {
            raw
        };
        // The assembled base for the premise aggregate: the step's two
        // components' pre-scaling sum. A zero draw reports no base, the same
        // "no positive weight" answer the aggregate gives every switched-off
        // load.
        let last_nominal_draw_w =
            (snapshot.nominal_electric_w > 0.0).then_some(snapshot.nominal_electric_w);
        // An immediate island transfer energizes the bus for only part of
        // the outage's first step: the compressor and the moisture it
        // removes run for the energized fraction.
        let availability = BusAvailability::of(&env.grid, self.electrical_bus_id());
        let mut snapshot = snapshot;
        let switchover_unserved_w = availability.unserved(snapshot.electric_power_w);
        snapshot.electric_power_w = availability.served(snapshot.electric_power_w);
        snapshot.sensible_gain_w = availability.served(snapshot.sensible_gain_w);
        snapshot.latent_removal_w = availability.served(snapshot.latent_removal_w);
        snapshot.water_removal_l_day = availability.served(snapshot.water_removal_l_day);
        snapshot.parasitic_electric_w = availability.served(snapshot.parasitic_electric_w);
        self.check_part_load_bounds(snapshot.plf, snapshot.rtf)?;
        #[cfg(feature = "observe")]
        {
            tracing::debug!(
                dehumidifier = %self.descriptor.name,
                plr = snapshot.plr,
                plf = snapshot.plf,
                rtf = snapshot.rtf,
                "dehumidifier part-load cycle metrics"
            );
            if snapshot.rtf > snapshot.plr {
                tracing::debug!(
                    dehumidifier = %self.descriptor.name,
                    plf = snapshot.plf,
                    plr = snapshot.plr,
                    rtf = snapshot.rtf,
                    "rtf > plr: cycling losses applied"
                );
            }
            if let Some(parasitic) = self.off_cycle_parasitic_load_w
                && !self.is_on
            {
                let parasitic_energy_j = parasitic * dt.as_secs_f64();
                tracing::debug!(
                    dehumidifier = %self.descriptor.name,
                    off_cycle_parasitic_w = parasitic,
                    parasitic_energy_j,
                    "dehumidifier off-cycle parasitic load active: {parasitic} W, accumulated {parasitic_energy_j} J this step"
                );
            }
        }
        // Rule R1: Q from the already-computed real power (whole-unit pf
        // 0.96). The dehumidifier is a sealed unit whose energy-factor model
        // never splits the small internal fan from the compressor, so the
        // single-component whole-unit pf is deliberate (unlike ducted HVAC,
        // which computes Q per component - see `hvac::reactive`).
        let reactive_power_var = self.zip.reactive_var_cached(
            &self.zip_pf_cache,
            snapshot.electric_power_w,
            env.grid.bus_voltage_pu(self.electrical_bus_id()),
        );
        if snapshot.electric_power_w > 0.0 || reactive_power_var != 0.0 {
            ports.accumulate(&PortContribution::Electrical {
                active_power_w: snapshot.electric_power_w,
                reactive_power_var,
                bus_id: self.electrical_bus_id(),
                switchover_unserved_w,
            })?;
        }
        if snapshot.sensible_gain_w != 0.0 || snapshot.latent_removal_w != 0.0 {
            ports.accumulate(&PortContribution::Thermal {
                zone: zone_id,
                sensible_gain_w: snapshot.sensible_gain_w,
                radiant_gain_w: 0.0,
                latent_gain_w: -snapshot.latent_removal_w,
                category: ThermalCategory::HvacDehumidification,
            })?;
        }

        let water_removal_kg_s =
            snapshot.water_removal_l_day * KG_PER_LITER_WATER / SECONDS_PER_DAY;
        if water_removal_kg_s.abs() > 0.0 {
            ports.accumulate(&PortContribution::Humidity {
                zone: zone_id,
                moisture_mass_flow_kg_s: -water_removal_kg_s,
                paired_latent_gain_w: -snapshot.latent_removal_w,
            })?;
        }

        let water_removed_l = snapshot.water_removal_l_day * dt.as_secs_f64() / SECONDS_PER_DAY;
        self.accumulated_water_removal_l += water_removed_l.max(0.0);
        let electric_w = snapshot.electric_power_w.max(0.0);
        // Publish a mode consistent with the step's actual flows, as
        // `validate_core_contract` requires: an off-cycle step that still draws
        // the parasitic load is `Standby`, never `Off` with non-zero power, and
        // an active step with zero flow resolves to `Standby`.
        let published_mode = if snapshot.rtf == 0.0 && electric_w > 0.0 {
            OperatingMode::Standby
        } else {
            self.operating_mode.resolve_idle(electric_w > 0.0, None)
        };
        self.write_step_telemetry(snapshot);
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.reactive_power_kvar,
            tk::REACTIVE_POWER_KVAR,
            reactive_power_var,
        );
        let temp_locked_out = match (self.min_operating_temp_c, self.max_operating_temp_c) {
            (Some(min), _) if zone.temperature_c < min => true,
            (_, Some(max)) if zone.temperature_c > max => true,
            _ => false,
        };
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.temperature_lockout,
            tk::TEMPERATURE_LOCKOUT,
            if temp_locked_out { 1.0 } else { 0.0 },
        );
        self.telemetry.set_existing_cached(
            &mut self.telemetry_caches.inlet_air_temp_c,
            tk::INLET_AIR_TEMP_C,
            zone.temperature_c,
        );
        // Publish the latent removal on the core output under the documented
        // sign convention (negative = moisture condensed from zone air),
        // matching the thermal port's `latent_gain_w`. The canonical positive
        // zero avoids an IEEE-754 `-0.0` on a zero-removal step and keeps the
        // value non-positive for `validate_core_contract`.
        let latent_cooling_w = if snapshot.latent_removal_w > 0.0 {
            -snapshot.latent_removal_w
        } else {
            0.0
        };
        self.core_output = CoreOutput {
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(electric_w)),
                reactive_power_var: Some(reactive_power_var),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                latent_cooling_w: Some(latent_cooling_w),
            },
            state: CoreState {
                operating_mode: Some(published_mode),
                soc: None,
                speed_index: None,
                setpoint_c: None,
            },
            performance: CorePerformance::default(),
        };
        // The base commits only after the step's fallible work: a failed
        // step leaves the checkpointed state unchanged.
        self.last_nominal_draw_w = last_nominal_draw_w;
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

    fn save_state(&self) -> crate::Result<Vec<u8>> {
        try_save_versioned(
            &DehumidifierState {
                is_on: self.is_on,
                accumulated_water_removal_l: self.accumulated_water_removal_l,
                target_rh: self.target_rh,
                min_rh: self.min_rh,
                max_rh: self.max_rh,
                mode_override: self.mode_override,
            },
            Self::checkpoint_version(),
            "Dehumidifier",
        )
    }

    fn save_rollback_state(&self) -> crate::Result<crate::EquipmentRollback> {
        Ok(crate::serial::save_core_rollback(
            self.save_state()?,
            &self.core_output,
            &self.telemetry,
            crate::serial::RollbackExtra::Dehumidifier {
                operating_mode: self.operating_mode,
                last_nominal_draw_w: self.last_nominal_draw_w,
                nonpositive_curve_warned: self.nonpositive_curve_warned,
            },
        ))
    }

    fn rollback_state(&mut self, state: &crate::EquipmentRollback) -> crate::ComponentRollback {
        crate::serial::rollback_core_snapshot(state, "Dehumidifier", self.descriptor().id, |snap| {
            let (operating_mode, last_nominal_draw_w, nonpositive_curve_warned) =
                snap.extra_dehumidifier("Dehumidifier", self.descriptor().id)?;
            self.load_state(&snap.checkpoint)?;
            self.operating_mode = operating_mode;
            self.last_nominal_draw_w = last_nominal_draw_w;
            self.nonpositive_curve_warned = nonpositive_curve_warned;
            self.telemetry.clone_from(&snap.telemetry);
            self.core_output.clone_from(&snap.core_output);
            Ok(())
        })
    }

    fn load_state(&mut self, state: &[u8]) -> crate::Result<()> {
        let decoded: DehumidifierState = load_versioned(
            state,
            Self::checkpoint_version(),
            "Dehumidifier",
            self.descriptor().id,
        )?;
        self.is_on = decoded.is_on;
        self.accumulated_water_removal_l = decoded.accumulated_water_removal_l;
        self.target_rh = decoded.target_rh;
        self.min_rh = decoded.min_rh;
        self.max_rh = decoded.max_rh;
        self.mode_override = decoded.mode_override;
        self.nonpositive_curve_warned = false;
        self.operating_mode = if self.is_on {
            OperatingMode::Cooling
        } else {
            OperatingMode::Off
        };
        // The checkpoint carries no committed electric power (only the
        // `is_on` dispatch and the RH control state), so the restore
        // publishes zero flow - and the mode must be resolved to the
        // zero-flow truth the same way (active → `Standby`, which the
        // mode/flow guard does not count as active), keeping
        // `update_control` (which reports `self.operating_mode`) and the
        // published output on the same restore-instant state. The next
        // step re-derives the mode from the restored `is_on` dispatch.
        self.operating_mode = self.operating_mode.resolve_idle(false, None);
        // The checkpoint carries no committed power, so the restore instant
        // has no assembled base either: a non-positive draw reports none,
        // and a pre-restore base must not survive into the zero-flow
        // instant.
        self.last_nominal_draw_w = None;
        self.write_step_telemetry(PerformanceSnapshot {
            water_removal_l_day: self.telemetry.get(tk::WATER_REMOVAL_L_DAY).unwrap_or(0.0),
            electric_power_w: self.telemetry.get(tk::ELECTRIC_POWER_W).unwrap_or(0.0),
            latent_removal_w: self.telemetry.get(tk::LATENT_REMOVAL_W).unwrap_or(0.0),
            sensible_gain_w: self.telemetry.get(tk::SENSIBLE_GAIN_W).unwrap_or(0.0),
            plr: 0.0,
            plf: 1.0,
            rtf: 0.0,
            parasitic_electric_w: self.telemetry.get(tk::PARASITIC_ELECTRIC_W).unwrap_or(0.0),
            // The checkpoint does not carry the assembled base; the zero-flow
            // restore instant publishes none, and the next step re-derives it.
            nominal_electric_w: 0.0,
        });
        self.core_output = CoreOutput {
            // Rebuild the restore-instant output from the persisted state
            // - the zero-flow truth: the checkpoint does not carry the
            // committed electric power (only the `is_on` dispatch and the
            // RH control state), so a running checkpoint cannot
            // consistently publish its flow, and an active mode (`Cooling`)
            // with zero flow is a Rule 1 violation. Publish `Off` with zero
            // flows - the honest restore-instant state; the next step
            // re-derives the mode from the restored `is_on` dispatch and
            // recomputes the flow. `CoreOutput::default()` (all fields
            // `None`) violates the presence rules for every declared
            // capability (ELECTRIC/HAS_MODE/REACTIVE) - the restore
            // contract is that a checkpoint restores a state
            // `validate_core_contract` accepts.
            flows: CoreFlows {
                electric_w: Some(ElectricPower::Consumption(0.0)),
                reactive_power_var: Some(0.0),
                fuel_w: None,
                thermal_output_w: None,
                sensible_cooling_w: None,
                // The zero-flow restore instant reports the dehumidifier's
                // declared latent flow at canonical zero, matching its
                // zeroed electric and reactive flows.
                latent_cooling_w: Some(0.0),
            },
            state: CoreState {
                operating_mode: Some(self.operating_mode),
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
            ControlSignal::HumiditySetpoint {
                target_rh,
                min_rh,
                max_rh,
            } => {
                let target = parse_rh_fraction(*target_rh, "target_rh")?;
                let min = (*min_rh)
                    .map(|v| parse_rh_fraction(v, KEY_MIN_RH))
                    .transpose()?;
                let max = (*max_rh)
                    .map(|v| parse_rh_fraction(v, KEY_MAX_RH))
                    .transpose()?;
                let (min, max) = resolve_rh_band(target, min, max)?;
                self.target_rh = target;
                self.min_rh = min;
                self.max_rh = max;
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.target_rh,
                    tk::TARGET_RH,
                    self.target_rh,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.min_rh,
                    tk::MIN_RH,
                    self.min_rh,
                );
                self.telemetry.set_existing_cached(
                    &mut self.telemetry_caches.max_rh,
                    tk::MAX_RH,
                    self.max_rh,
                );
            }
            ControlSignal::ModeOverride { mode } => {
                self.mode_override = Some(*mode);
            }
            ControlSignal::ModeOverrideRelease => {
                self.mode_override = None;
            }
            _ => {}
        }
        Ok(())
    }
}

pub fn register_with_registry(registry: &mut EquipmentRegistry) {
    registry.register(
        "Dehumidifier",
        Box::new(|config| Box::new(Dehumidifier::new(config))),
    );
}

fn parse_rh_fraction(value: f64, field: &str) -> crate::Result<f64> {
    if !value.is_finite() {
        return Err(HaresError::Equipment(format!("{field} must be finite")));
    }
    let normalized = if value > RH_MAX_FRACTION && value <= 100.0 {
        value / 100.0
    } else {
        value
    };
    if !(RH_MIN_FRACTION..=RH_MAX_FRACTION).contains(&normalized) {
        return Err(HaresError::Equipment(format!(
            "{field} must be in [0,1] fraction (or [0,100] percent), got {value}"
        )));
    }
    Ok(normalized)
}

fn resolve_rh_band(
    target_rh: f64,
    min_rh: Option<f64>,
    max_rh: Option<f64>,
) -> crate::Result<(f64, f64)> {
    let min = min_rh.unwrap_or(target_rh - DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION);
    let max = max_rh.unwrap_or(target_rh + DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION);
    if !min.is_finite() || !max.is_finite() {
        return Err(HaresError::Equipment(
            "min_rh and max_rh must be finite".to_string(),
        ));
    }
    if min >= max {
        return Err(HaresError::Equipment(format!(
            "invalid RH deadband: min_rh ({min}) must be < max_rh ({max})"
        )));
    }
    Ok((
        min.clamp(RH_MIN_FRACTION, RH_MAX_FRACTION),
        max.clamp(RH_MIN_FRACTION, RH_MAX_FRACTION),
    ))
}

fn default_telemetry() -> Telemetry {
    let mut telemetry = Telemetry::with_capacity(17);
    telemetry.insert(tk::WATER_REMOVAL_L_DAY, 0.0);
    telemetry.insert(tk::ELECTRIC_POWER_W, 0.0);
    telemetry.insert(tk::ELECTRIC_KW, 0.0);
    telemetry.insert(tk::REACTIVE_POWER_KVAR, 0.0);
    telemetry.insert(tk::LATENT_REMOVAL_W, 0.0);
    telemetry.insert(tk::SENSIBLE_GAIN_W, 0.0);
    telemetry.insert(tk::MOISTURE_MASS_FLOW_KG_S, 0.0);
    telemetry.insert(tk::TARGET_RH, DEFAULT_TARGET_RH_FRACTION);
    telemetry.insert(
        tk::MIN_RH,
        DEFAULT_TARGET_RH_FRACTION - DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION,
    );
    telemetry.insert(
        tk::MAX_RH,
        DEFAULT_TARGET_RH_FRACTION + DEFAULT_DEADBAND_HALF_WIDTH_RH_FRACTION,
    );
    telemetry.insert(tk::IS_ON, 0.0);
    telemetry.insert(tk::PART_LOAD_RATIO, 0.0);
    telemetry.insert(tk::PART_LOAD_FACTOR, 1.0);
    telemetry.insert(tk::RUNTIME_FRACTION, 0.0);
    telemetry.insert(tk::PARASITIC_ELECTRIC_W, 0.0);
    telemetry.insert(tk::TEMPERATURE_LOCKOUT, 0.0);
    telemetry.insert(tk::INLET_AIR_TEMP_C, 0.0);
    telemetry
}

fn telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::flow_mean(
            tk::WATER_REMOVAL_L_DAY,
            hares_types::Unit::LitrePerDay,
            "Water removed from air at current conditions",
        ),
        TelemetryField::power_w(tk::ELECTRIC_POWER_W, "Compressor + fan electric power draw"),
        TelemetryField::power_kw(
            tk::ELECTRIC_KW,
            "Total electric draw (kW, for dwelling power aggregation)",
        ),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging), compressor pf 0.96",
        ),
        TelemetryField::power_w(tk::LATENT_REMOVAL_W, "Latent cooling removed from zone air"),
        TelemetryField::power_w(
            tk::SENSIBLE_GAIN_W,
            "Sensible heat gain dumped back to zone",
        ),
        TelemetryField::flow_mean(
            tk::MOISTURE_MASS_FLOW_KG_S,
            hares_types::Unit::KilogramPerSecond,
            "Moisture mass removal rate (negative = dehumidification)",
        ),
        TelemetryField::ratio_fraction(tk::TARGET_RH, "Active RH setpoint target"),
        TelemetryField::ratio_fraction(tk::MIN_RH, "Deadband lower bound"),
        TelemetryField::ratio_fraction(tk::MAX_RH, "Deadband upper bound"),
        TelemetryField::boolean(tk::IS_ON, "1 when compressor/fan are on, else 0"),
        TelemetryField::ratio(
            tk::PART_LOAD_RATIO,
            "Part-load ratio: fraction of rated capacity needed",
        ),
        TelemetryField::ratio(
            tk::PART_LOAD_FACTOR,
            "Part-load factor: cycling efficiency correction (PLF_MIN ≤ PLF ≤ 1.0)",
        ),
        TelemetryField::ratio(tk::RUNTIME_FRACTION, "Runtime fraction: PLR / PLF").not_nullable(),
        TelemetryField::power_w(
            tk::PARASITIC_ELECTRIC_W,
            "Actual off-cycle parasitic electric draw (standby electronics, controls, crankcase heater); scaled by the off-cycle fraction and zero during grid outage",
        ),
        TelemetryField::boolean(
            tk::TEMPERATURE_LOCKOUT,
            "1.0 when the dehumidifier is locked out by inlet air temperature limits; 0.0 otherwise",
        ),
        TelemetryField::temp_c(
            tk::INLET_AIR_TEMP_C,
            "Inlet air dry-bulb temperature at the dehumidifier inlet",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{Duration as ChronoDuration, FixedOffset, TimeZone};
    use hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;
    use hares_types::{
        ControlSignal, EnvironmentState, ExecutionStage, GridState, HumidityAccumulator,
        OperatingMode, PortSlots, ThermalAccumulator, WeatherState, ZoneId, ZoneState,
        telemetry_keys as tk,
    };

    use super::{
        Dehumidifier, IEF_PORTABLE_RATING_DB_C, IEF_WHOLE_HOME_RATING_DB_C, KG_PER_LITER_WATER,
        SECONDS_PER_DAY,
    };
    use crate::{Equipment, EquipmentConfig, EquipmentRegistry};

    const TOLERANCE_REL: f64 = 1e-9;

    fn approx_eq(a: f64, b: f64) {
        let denom = b.abs().max(1e-12);
        let rel_err = (a - b).abs() / denom;
        assert!(
            rel_err <= TOLERANCE_REL,
            "values differ: left={a}, right={b}, rel_err={rel_err}"
        );
    }

    fn env(relative_humidity: f64) -> EnvironmentState {
        env_with_temp(26.666_666_666_7, relative_humidity)
    }

    fn env_with_temp(temperature_c: f64, relative_humidity: f64) -> EnvironmentState {
        // Compute humidity_ratio from desired RH so the computed accessor
        // zone_relative_humidity() returns the intended value.
        let pressure_pa = 101_325.0;
        let p_sat = hares_physics::psychrometrics::saturation_pressure_pa(temperature_c);
        let p_v = (relative_humidity * p_sat).clamp(0.0, p_sat * 0.9999);
        let humidity_ratio = if p_v > 0.0 {
            hares_physics::psychrometrics::EPSILON * p_v / (pressure_pa - p_v)
        } else {
            0.0
        };
        EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: ZoneId(1),
                temperature_c,
                humidity_ratio,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 30.0,
                outdoor_humidity_ratio: 0.012,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 0.0,
                ground_temp_c: 20.0,
                sky_temp_c: 15.0,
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
                .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .unwrap(),
            time_res: ChronoDuration::seconds(60),
            price_signal: Default::default(),
            electrical: Default::default(),
        }
    }

    fn config() -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Test Dehumidifier".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: Some(1),
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap()
    }

    /// Rebuild a dehumidifier config with explicit operating-temperature
    /// limits: `Some(None)` disables a side, `Some(Some(c))` overrides it, and
    /// `None` keeps the documented default.
    fn with_operating_limits(
        base: &EquipmentConfig,
        min: Option<Option<f64>>,
        max: Option<Option<f64>>,
    ) -> EquipmentConfig {
        let mut typed = base
            .typed::<crate::DehumidifierConfig>()
            .expect("dehumidifier config")
            .clone();
        typed.min_operating_temp_c = min;
        typed.max_operating_temp_c = max;
        EquipmentConfig::from_typed(base.name.clone(), "Dehumidifier".to_string(), typed)
            .expect("config")
    }

    fn ports() -> PortSlots {
        PortSlots {
            thermal: vec![ThermalAccumulator::new(ZoneId(1))],
            humidity: vec![HumidityAccumulator::new(ZoneId(1))],
            ..PortSlots::default()
        }
    }

    fn assert_canonical_zero_latent(eq: &Dehumidifier) {
        let latent = eq
            .core_output()
            .flows
            .latent_cooling_w
            .expect("dehumidifier publishes its declared latent flow");
        assert_eq!(latent, 0.0);
        assert!(
            !latent.is_sign_negative(),
            "zero latent removal must publish canonical positive zero"
        );
    }

    #[test]
    fn off_outputs_are_zero() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        let mut slots = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(eq.update_control(&env(0.40)), OperatingMode::Off);
        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::LATENT_REMOVAL_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::SENSIBLE_GAIN_W), Some(0.0));
        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(slots.thermal[0].latent_gain_w, 0.0);
        assert_canonical_zero_latent(&eq);
    }

    /// Grid outage (de-energized bus): compressor/fan have no supply -
    /// forced off at the control level even at high RH. Islanded homes keep
    /// dehumidifying; humidistat control resumes on restoration.
    #[test]
    fn grid_outage_forces_dehumidifier_off_and_islanded_home_keeps_running() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();

        // Baseline: high RH → runs.
        assert_eq!(eq.update_control(&env(0.60)), OperatingMode::Cooling);

        // Utility outage: forced off, zero outputs.
        let mut env_outage = env(0.60);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(eq.update_control(&env_outage), OperatingMode::Off);
        let mut slots = ports();
        eq.step(&env_outage, Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(slots.thermal[0].latent_gain_w, 0.0);
        assert_canonical_zero_latent(&eq);

        // Islanded: bus energized by a backup source → runs again.
        let mut env_islanded = env(0.60);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        assert_eq!(eq.update_control(&env_islanded), OperatingMode::Cooling);

        // Restoration: humidistat control resumes.
        assert_eq!(eq.update_control(&env(0.60)), OperatingMode::Cooling);
    }

    /// Grid outage with off-cycle parasitic load configured: the parasitic
    /// standby draw must be zeroed when the bus is de-energized, matching
    /// the tankless.rs/resistance.rs/heat_pump_wh.rs precedent.
    /// Off-cycle parasitic loads rely on grid electricity; they have no
    /// source during an unpowered outage.
    #[test]
    fn parasitic_load_blocked_during_grid_outage() {
        let cfg = config_with_parasitic(Some(5.0));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        // Baseline: off at low RH, parasitic draws 5.0 W.
        let mut slots_on = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots_on)
            .unwrap();
        assert_eq!(slots_on.electrical.load_power_w, 5.0);
        assert_eq!(slots_on.thermal[0].sensible_gain_w, 5.0);
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(5.0));

        // Utility outage: zero parasitic; no electrical or sensible output.
        let mut env_outage = env(0.40);
        env_outage.grid.voltage_pu = 0.0;
        assert_eq!(eq.update_control(&env_outage), OperatingMode::Off);
        let mut slots_outage = ports();
        eq.step(&env_outage, Duration::from_secs(60), &mut slots_outage)
            .unwrap();
        assert_eq!(slots_outage.electrical.load_power_w, 0.0);
        assert_eq!(slots_outage.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(slots_outage.thermal[0].latent_gain_w, 0.0);
        // Telemetry must agree with the port contribution: no phantom
        // parasitic draw reported while the bus is de-energized.
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(0.0));

        // Islanded: bus energized by backup → parasitic resumes.
        let mut env_islanded = env(0.40);
        env_islanded.grid.voltage_pu = 0.0;
        env_islanded.grid.island_bus_voltage_pu = Some(1.0);
        assert_eq!(eq.update_control(&env_islanded), OperatingMode::Off);
        let mut slots_islanded = ports();
        eq.step(&env_islanded, Duration::from_secs(60), &mut slots_islanded)
            .unwrap();
        assert_eq!(slots_islanded.electrical.load_power_w, 5.0);
        assert_eq!(slots_islanded.thermal[0].sensible_gain_w, 5.0);
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(5.0));
    }

    #[test]
    fn partial_bus_availability_scales_off_cycle_parasitic_draw() {
        let cfg = config_with_parasitic(Some(5.0));
        let run = |state: &EnvironmentState| {
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            let mut slots = ports();
            eq.step(state, Duration::from_secs(60), &mut slots).unwrap();
            (eq, slots)
        };

        let full = run(&env(0.40));
        let mut transfer_env = env(0.40);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        approx_eq(partial.1.electrical.load_power_w, 2.5);
        approx_eq(partial.1.thermal[0].sensible_gain_w, 2.5);
        approx_eq(
            partial.0.telemetry().get(tk::PARASITIC_ELECTRIC_W).unwrap(),
            full.0.telemetry().get(tk::PARASITIC_ELECTRIC_W).unwrap() * 0.5,
        );
    }

    #[test]
    fn deadband_turns_on_and_off_with_hold_behavior() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        // target=0.50 -> min=0.4875, max=0.5125
        assert_eq!(eq.update_control(&env(0.53)), OperatingMode::Cooling);
        assert_eq!(eq.update_control(&env(0.50)), OperatingMode::Cooling);
        assert_eq!(eq.update_control(&env(0.48)), OperatingMode::Off);
        assert_eq!(eq.update_control(&env(0.47)), OperatingMode::Off);
        assert_eq!(eq.update_control(&env(0.50)), OperatingMode::Off);
    }

    /// The pure Step 1c preview returns the exact humidistat decision the
    /// committing pass lands on across the hysteresis sequence, including a
    /// forced-off override.
    #[test]
    fn preview_matches_the_committing_humidistat_decision() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        for rh in [0.53, 0.50, 0.48, 0.47, 0.50] {
            let env = env(rh);
            let preview = eq.preview_hvac_call(&env);
            let committed = eq.update_control(&env) == OperatingMode::Cooling;
            assert_eq!(
                preview, committed,
                "the preview must match the commit at RH {rh}"
            );
        }

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        let env = env(0.60);
        assert!(!eq.preview_hvac_call(&env));
        assert_eq!(eq.update_control(&env), OperatingMode::Off);
    }

    /// At the AHAM rated condition (80 F / 60 % RH) the raw Winkler (2011)
    /// curves multiply the rated capacity and energy factor directly: the
    /// reference CAP-FT is 0.985984733 and EF-FT is 0.984755502, with no
    /// rated-point renormalization.
    #[test]
    fn rated_condition_outputs_follow_the_raw_curves() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();

        eq.update_control(&env(0.60));
        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let water_l_day = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let electric_power_w = eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
        let latent_removal_w = eq.telemetry().get(tk::LATENT_REMOVAL_W).unwrap();

        // 70 pints/day to liters/day (uom uses 4.731765E-4 m^3/pint = 0.4731765 L/pint).
        let rated_l_day = 70.0 * 0.473_176_5;
        let wr_multiplier = 0.985_984_733_000;
        let ef_multiplier = 0.984_755_502_000;
        approx_eq(water_l_day, rated_l_day * wr_multiplier);

        let expected_electric_w =
            (rated_l_day * wr_multiplier / SECONDS_PER_DAY) * 3_600_000.0 / (2.0 * ef_multiplier);
        approx_eq(electric_power_w, expected_electric_w);
        let expected_latent_w =
            (rated_l_day * wr_multiplier / SECONDS_PER_DAY) * LATENT_HEAT_VAPORISATION_0C_J_KG;
        approx_eq(latent_removal_w, expected_latent_w);
    }

    #[test]
    fn partial_bus_availability_scales_moisture_removal_with_electric_input() {
        let cfg = config();
        let run = |state: &EnvironmentState| {
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, state).unwrap();
            eq.update_control(state);
            let mut slots = ports();
            eq.step(state, Duration::from_secs(60), &mut slots).unwrap();
            (eq, slots)
        };

        let full = run(&env(0.60));
        let mut transfer_env = env(0.60);
        transfer_env.grid.voltage_pu = 0.0;
        transfer_env.grid.island_bus_voltage_pu = Some(1.0);
        transfer_env.grid.main_energized_fraction = 0.5;
        let partial = run(&transfer_env);

        let full_water = full.0.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let partial_water = partial.0.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        assert!(full_water > 0.0);
        approx_eq(partial_water, full_water * 0.5);
        approx_eq(
            partial.1.humidity[0].moisture_mass_flow_kg_s,
            full.1.humidity[0].moisture_mass_flow_kg_s * 0.5,
        );
        approx_eq(
            partial.1.electrical.load_power_w,
            full.1.electrical.load_power_w * 0.5,
        );
        let full_latent = full
            .0
            .core_output()
            .flows
            .latent_cooling_w
            .expect("the full-availability step publishes its latent cooling");
        let partial_latent = partial
            .0
            .core_output()
            .flows
            .latent_cooling_w
            .expect("the partial-availability step publishes its latent cooling");
        assert!(full_latent < 0.0);
        approx_eq(partial_latent, full_latent * 0.5);
        approx_eq(partial_latent, partial.1.thermal[0].latent_gain_w);
    }

    #[test]
    fn energy_balance_and_ports_are_consistent() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.62)).unwrap();

        eq.update_control(&env(0.62));
        let mut slots = ports();
        eq.step(&env(0.62), Duration::from_secs(60), &mut slots)
            .unwrap();

        let electric_power_w = eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
        let latent_removal_w = eq.telemetry().get(tk::LATENT_REMOVAL_W).unwrap();
        let sensible_gain_w = eq.telemetry().get(tk::SENSIBLE_GAIN_W).unwrap();

        approx_eq(sensible_gain_w, latent_removal_w + electric_power_w);
        approx_eq(slots.electrical.load_power_w, electric_power_w);
        approx_eq(slots.thermal[0].sensible_gain_w, sensible_gain_w);
        approx_eq(slots.thermal[0].latent_gain_w, -latent_removal_w);

        let latent_cooling_w = eq
            .core_output()
            .flows
            .latent_cooling_w
            .expect("an active step publishes its latent cooling");
        assert!(latent_cooling_w < 0.0);
        approx_eq(latent_cooling_w, -latent_removal_w);
        approx_eq(latent_cooling_w, slots.thermal[0].latent_gain_w);
        // A dehumidifier adds net sensible heat, so it declares no thermal
        // capability: the cooling flows stay latent-only.
        assert_eq!(eq.core_output().flows.thermal_output_w, None);
        assert_eq!(eq.core_output().flows.sensible_cooling_w, None);
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("an active dehumidifier step must satisfy the core contract");
    }

    /// Checkpoint restore publishes zero committed power and an idle mode that
    /// satisfies `validate_core_contract`'s presence and mode/flow rules for
    /// the declared ELECTRIC/HAS_MODE/REACTIVE capabilities.
    #[test]
    fn restored_checkpoint_output_satisfies_the_core_contract() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.62)).unwrap();

        eq.update_control(&env(0.62));
        let mut slots = ports();
        eq.step(&env(0.62), Duration::from_secs(60), &mut slots)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = Dehumidifier::new(cfg.clone());
        restored.init(&config(), &env(0.62)).unwrap();
        restored.load_state(&state).unwrap();

        hares_types::validate_core_contract(
            restored.descriptor(),
            restored.core_output(),
            &mut Vec::new(),
        )
        .expect("a dehumidifier checkpoint must restore a contract-valid output");
        assert_canonical_zero_latent(&restored);

        // The restore instant publishes no draw, so it carries no assembled
        // base: a used instance's pre-restore base must not survive into
        // it (`nominal_electric_draw_w` is `None` when the moment drew
        // nothing).
        let mut used = Dehumidifier::new(cfg);
        used.init(&config(), &env(0.62)).unwrap();
        used.update_control(&env(0.62));
        let mut slots = ports();
        used.step(&env(0.62), Duration::from_secs(60), &mut slots)
            .unwrap();
        assert!(
            used.nominal_electric_draw_w().is_some(),
            "fixture: the running step reports its assembled base"
        );
        used.load_state(&state).unwrap();
        assert_eq!(
            used.nominal_electric_draw_w(),
            None,
            "the zero-flow restore instant carries no base: the pre-restore \
             step's base must not survive"
        );
    }

    #[test]
    fn save_load_round_trip_preserves_state_and_subsequent_output() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.62)).unwrap();

        eq.update_control(&env(0.62));
        let mut slots_a = ports();
        eq.step(&env(0.62), Duration::from_secs(60), &mut slots_a)
            .unwrap();
        let state = eq.save_state().unwrap();

        let mut restored = Dehumidifier::new(cfg.clone());
        restored.init(&cfg, &env(0.62)).unwrap();
        restored.load_state(&state).unwrap();
        restored.update_control(&env(0.62));
        let mut slots_b = ports();
        restored
            .step(&env(0.62), Duration::from_secs(60), &mut slots_b)
            .unwrap();

        approx_eq(
            restored.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap(),
            eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap(),
        );
        approx_eq(
            restored.telemetry().get(tk::ELECTRIC_POWER_W).unwrap(),
            eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap(),
        );
        approx_eq(
            restored.telemetry().get(tk::LATENT_REMOVAL_W).unwrap(),
            eq.telemetry().get(tk::LATENT_REMOVAL_W).unwrap(),
        );
        approx_eq(
            restored.telemetry().get(tk::SENSIBLE_GAIN_W).unwrap(),
            eq.telemetry().get(tk::SENSIBLE_GAIN_W).unwrap(),
        );

        let restored_latent = restored
            .core_output()
            .flows
            .latent_cooling_w
            .expect("the post-restore active step publishes its latent cooling");
        let direct_latent = eq
            .core_output()
            .flows
            .latent_cooling_w
            .expect("the direct active step publishes its latent cooling");
        assert!(direct_latent < 0.0);
        approx_eq(restored_latent, direct_latent);
        approx_eq(restored_latent, slots_b.thermal[0].latent_gain_w);
    }

    #[test]
    fn control_signal_applies_setpoint_and_mode_override() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.45)).unwrap();
        eq.apply_control(&ControlSignal::HumiditySetpoint {
            target_rh: 0.55,
            min_rh: None,
            max_rh: None,
        })
        .unwrap();
        approx_eq(eq.telemetry().get(tk::TARGET_RH).unwrap(), 0.55);
        approx_eq(eq.telemetry().get(tk::MIN_RH).unwrap(), 0.5375);
        approx_eq(eq.telemetry().get(tk::MAX_RH).unwrap(), 0.5625);
        assert_eq!(eq.update_control(&env(0.58)), OperatingMode::Cooling);

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();
        assert_eq!(eq.update_control(&env(0.90)), OperatingMode::Off);
    }

    #[test]
    fn registry_includes_dehumidifier_and_thermal_stage() {
        let registry = EquipmentRegistry::new();
        let eq = registry.create("Dehumidifier", config()).unwrap();
        assert_eq!(eq.descriptor().stage, ExecutionStage::Thermal);
    }

    #[test]
    fn standby_mode_override_results_in_zero_power() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.90)).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Standby,
        })
        .unwrap();

        let mode = eq.update_control(&env(0.90));
        assert_eq!(mode, OperatingMode::Off);
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(0.0));

        let mut slots = ports();
        eq.step(&env(0.90), Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(slots.electrical.load_power_w, 0.0);
    }

    #[test]
    fn cooling_mode_override_results_in_active_operation() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();

        let mode = eq.update_control(&env(0.40));
        assert_eq!(mode, OperatingMode::Cooling);

        let mut slots = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(1.0));
        assert!(eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap() > 0.0);
        assert!(slots.electrical.load_power_w > 0.0);
    }

    #[test]
    fn off_mode_override_results_in_no_operation() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.90)).unwrap();

        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Off,
        })
        .unwrap();

        let mode = eq.update_control(&env(0.90));
        assert_eq!(mode, OperatingMode::Off);
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(0.0));

        let mut slots = ports();
        eq.step(&env(0.90), Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(slots.electrical.load_power_w, 0.0);
    }

    /// The dehumidifier must use the same h_fg constant as the humidity solver
    /// so that moisture mass round-trips without systematic error.
    ///
    /// The dehumidifier writes `latent_gain_w = -water_removal_kg_s * h_fg_dehumidifier`
    /// to the thermal port. The humidity solver converts back via:
    ///   delta_w = latent_gain_w * dt / (h_fg_solver * rho * V)
    /// For the moisture mass to round-trip (delta_w * rho * V == water_removal_kg_s * dt)
    /// both h_fg values must be identical.
    #[test]
    fn dehumidifier_h_fg_matches_physics_constant() {
        use hares_physics::constants::LATENT_HEAT_VAPORISATION_0C_J_KG;

        // The h_fg used inside the dehumidifier's performance_snapshot is exposed
        // indirectly: for a known water_removal_kg_s, latent_removal_w / water_removal_kg_s
        // must equal LATENT_HEAT_VAPORISATION_0C_J_KG (2_501_000 J/kg).
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();

        eq.update_control(&env(0.60));
        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let water_l_day = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let latent_removal_w = eq.telemetry().get(tk::LATENT_REMOVAL_W).unwrap();

        // Recover the h_fg the dehumidifier actually used: h_fg = W / (kg/s)
        let water_removal_kg_s = water_l_day * KG_PER_LITER_WATER / SECONDS_PER_DAY;
        let implied_h_fg = latent_removal_w / water_removal_kg_s;

        assert!(
            (implied_h_fg - LATENT_HEAT_VAPORISATION_0C_J_KG).abs() < 1.0,
            "dehumidifier uses h_fg = {implied_h_fg:.0} J/kg but humidity solver uses \
             LATENT_HEAT_VAPORISATION_0C_J_KG = {LATENT_HEAT_VAPORISATION_0C_J_KG:.0} J/kg; \
             this creates a {:.2}% moisture mass balance error",
            ((implied_h_fg - LATENT_HEAT_VAPORISATION_0C_J_KG).abs()
                / LATENT_HEAT_VAPORISATION_0C_J_KG)
                * 100.0
        );
    }

    /// Regression test: the dehumidifier writes its thermal contribution under
    /// `ThermalCategory::HvacDehumidification`, not `ThermalCategory::InternalGain`.
    ///
    /// A standalone dehumidifier is intentional mechanical conditioning equipment;
    /// attributing its sensible heat to InternalGain conflates mechanical output
    /// with passive gains (lighting, plug loads, occupants). EnergyPlus classifies
    /// the ZoneDehumidifier as zone HVAC equipment (Eng. Ref., Zone Equipment and
    /// Zone Forced Air Units).
    #[test]
    fn dehumidifier_thermal_category_is_hvac_not_internal_gain() {
        use hares_types::ThermalCategory;

        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));

        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let sensible = eq.telemetry().get(tk::SENSIBLE_GAIN_W).unwrap();
        assert!(
            sensible > 0.0,
            "expected non-zero sensible gain but got {sensible}"
        );

        // InternalGain bucket must be zero - the dehumidifier is not a passive gain.
        let internal_gain_bucket =
            slots.thermal[0].sensible_for_category(ThermalCategory::InternalGain);
        assert_eq!(
            internal_gain_bucket, 0.0,
            "dehumidifier wrote {internal_gain_bucket} W to InternalGain bucket; \
             dehumidifier contributions must be under HvacDehumidification"
        );

        // The dehumidifier's sensible gain must appear under HvacDehumidification.
        let dehumidification_bucket =
            slots.thermal[0].sensible_for_category(ThermalCategory::HvacDehumidification);
        approx_eq(dehumidification_bucket, sensible);
    }

    /// A physically correct biquadratic curve must produce strictly less water
    /// removal at 10°C than at the EnergyPlus rated condition (26.7°C / 60% RH).
    #[test]
    fn water_removal_decreases_below_rated_temperature() {
        // Rated condition: 26.7°C / 60% RH - should give full capacity.
        let cfg = config();
        let mut eq_rated = Dehumidifier::new(cfg.clone());
        eq_rated.init(&cfg, &env(0.60)).unwrap();
        eq_rated.update_control(&env_with_temp(26.666_666_666_7, 0.60));
        let mut slots_rated = ports();
        eq_rated
            .step(
                &env_with_temp(26.666_666_666_7, 0.60),
                Duration::from_secs(60),
                &mut slots_rated,
            )
            .unwrap();
        let wr_rated = eq_rated.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();

        // Cold condition: 10°C / 60% RH - refrigerant cycle is less effective,
        // so water removal must be strictly less than at rated conditions.
        // Disable temperature lockout for this test - it validates curve shape
        // at low temperature, not the operating limit gate.
        let cfg_cold = with_operating_limits(&cfg, Some(None), Some(None));
        let mut eq_cold = Dehumidifier::new(cfg_cold.clone());
        eq_cold.init(&cfg_cold, &env(0.60)).unwrap();
        eq_cold
            .apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Cooling,
            })
            .unwrap();
        eq_cold.update_control(&env_with_temp(10.0, 0.60));
        let mut slots_cold = ports();
        eq_cold
            .step(
                &env_with_temp(10.0, 0.60),
                Duration::from_secs(60),
                &mut slots_cold,
            )
            .unwrap();
        let wr_cold = eq_cold.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();

        assert!(
            wr_cold < wr_rated,
            "at 10°C water removal ({wr_cold:.4} L/day) must be less than at \
             26.7°C ({wr_rated:.4} L/day); identity curves mask all temperature dependence"
        );
    }

    /// At the AHAM rated condition (80 F / 60 % RH) the raw Winkler CAP-FT
    /// curve returns 0.985984733, so the rated capacity is multiplied by that
    /// value: the runtime no longer divides by a rated-point reference.
    #[test]
    fn water_removal_at_rated_condition_follows_the_raw_curve() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env_with_temp(26.666_666_666_7, 0.60));
        let mut slots = ports();
        eq.step(
            &env_with_temp(26.666_666_666_7, 0.60),
            Duration::from_secs(60),
            &mut slots,
        )
        .unwrap();

        let wr = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let rated = 70.0 * 0.473_176_5;
        approx_eq(wr, rated * 0.985_984_733_000);
    }

    /// Default deadband is 2.5% total (±1.25%) at the default 50% RH target.
    /// With a half-width of 0.0125, min_rh = 0.4875 and max_rh = 0.5125.
    #[test]
    fn default_deadband_produces_correct_min_max_in_telemetry() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        let min = eq.telemetry().get(tk::MIN_RH).unwrap();
        let max = eq.telemetry().get(tk::MAX_RH).unwrap();
        approx_eq(min, 0.4875);
        approx_eq(max, 0.5125);
    }

    // ── PLF cycling model tests ──────────────────────────────────────────

    /// At continuous full load (PLR = 1.0) the default OpenStudio-HPXML PLF
    /// curve returns 1.0, so PLF and RTF are both 1.0 and the step's output is
    /// the raw curve product with no cycling penalty.
    #[test]
    fn plf_at_full_load_is_identity() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));
        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();

        approx_eq(plr, 1.0);
        approx_eq(plf, 1.0);
        approx_eq(rtf, 1.0);

        // At PLR = 1.0 the PLF curve contributes no derating, so the output is
        // the raw Winkler CAP-FT product at 80 F / 60 % RH.
        let water_l_day = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let rated_l_day = 70.0 * 0.473_176_5;
        approx_eq(water_l_day, rated_l_day * 0.985_984_733_000);
    }

    /// At part load (PLR = 0.5) the default OpenStudio-HPXML PLF curve gives
    /// `0.90 + 0.10 * 0.5 = 0.95`, so RTF = PLR / PLF = 0.526315789474.
    #[test]
    fn plf_default_curve_at_half_load() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.53)).unwrap();
        // Turn on at 0.53 (above max_rh=0.5125).
        eq.update_control(&env(0.53));
        // Now run at 0.50 (mid-band, unit stays on from hysteresis).
        eq.update_control(&env(0.50));
        let mut slots = ports();
        eq.step(&env(0.50), Duration::from_secs(60), &mut slots)
            .unwrap();

        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();

        // PLR = 0.5 because RH is at the midpoint of the deadband:
        // plr = (0.50 - 0.4875) / (0.5125 - 0.4875) = 0.0125 / 0.025 = 0.5
        approx_eq(plr, 0.5);
        approx_eq(plf, 0.95);
        approx_eq(rtf, 0.5 / 0.95);

        // Water removal scales by PLR, so at half load it is well below rated.
        let wr_rated = 70.0 * 0.473_176_5;
        let wr_observed = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        assert!(
            wr_observed < wr_rated * 0.6,
            "water removal at half load ({wr_observed:.4}) should be well below \
             rated capacity ({wr_rated:.4})"
        );
        assert!(wr_observed > 0.0, "unit should still be removing moisture");
    }

    /// Verify PLF clamping at the PLR boundaries using a non-identity curve.
    ///
    /// - At PLR = 0, the cubic [0.7, 1.0, -0.7, 0.0] gives 0.7, clamped to [0.7, 1.0] → 0.7.
    /// - At PLR = 1.0, the same cubic gives 1.0, clamped to [1.0, 1.0] → 1.0.
    #[test]
    fn plf_clamping_at_boundaries() {
        // Analytical check of the default cubic curve.
        use hares_physics::biquadratic::cubic;
        let coeffs = [0.7, 1.0, -0.7, 0.0];

        // PLR = 0: cubic → 0.7, clamped to [0.7, 1.0] → 0.7
        let plf_at_0 = cubic(&coeffs, 0.0).clamp(0.7, 1.0);
        approx_eq(plf_at_0, 0.7);

        // PLR = 1.0: cubic → 0.7 + 1.0 - 0.7 = 1.0, clamped to [1.0, 1.0] → 1.0
        let plf_at_1 = cubic(&coeffs, 1.0).clamp(0.7, 1.0);
        approx_eq(plf_at_1, 1.0);

        // Verify through the dehumidifier at PLR=1.0 (rated conditions).
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));
        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();

        // At full load, PLF = 1.0 and RTF = 1.0.
        assert!(
            (plf - 1.0).abs() < 1e-9,
            "PLF at full load must be 1.0, got {plf}"
        );
        assert!(
            (rtf - 1.0).abs() < 1e-9,
            "RTF at full load must be 1.0, got {rtf}"
        );
    }

    /// PLR, PLF, and RTF telemetry fields must be present and populated
    /// after every step, even when the unit is off.
    #[test]
    fn plf_telemetry_fields_always_present() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        // Off state: PLR=0, PLF=1.0, RTF=0
        let mut slots = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots)
            .unwrap();

        assert!(eq.telemetry().get(tk::PART_LOAD_RATIO).is_some());
        assert!(eq.telemetry().get(tk::PART_LOAD_FACTOR).is_some());
        assert!(eq.telemetry().get(tk::RUNTIME_FRACTION).is_some());

        approx_eq(eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap(), 0.0);
        approx_eq(eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap(), 1.0);
        approx_eq(eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap(), 0.0);

        // On state: PLR > 0
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        eq.update_control(&env(0.60));
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        assert!(
            eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap() > 0.0,
            "PLR should be > 0 when unit is on at high humidity"
        );
    }

    /// Regression test: compare HARES dehumidifier output against EnergyPlus
    /// `CalcZoneDehumidifier` for matched configurations. EnergyPlus uses
    /// independent scalars: PLR for moisture output (line 858) and RTF for
    /// electric power (line 855). This test verifies HARES follows the same
    /// pattern by using a custom PLF curve that creates PLR ≠ RTF divergence
    /// at part load, and asserts the correct scalar is applied to each output.
    ///
    /// Test points:
    /// 1. Full load (PLR=1.0): PLR=RTF=1.0, outputs match rated capacity.
    /// 2. Part load (PLR=0.5) with PLF=0.7: water removal scales by PLR (0.5),
    ///    electric power scales by RTF (≈0.7143). The ratio water_removal / PLR
    ///    must equal the full-load water removal, proving the PLR scalar is
    ///    applied to moisture and NOT the electric scalar (RTF).
    #[test]
    fn energyplus_regression_independent_plr_rtf_scalars() {
        fn custom_eplus_dehumidifier_config(coeffs: Option<[f64; 4]>) -> EquipmentConfig {
            EquipmentConfig::from_typed(
                "E+ Regression".to_string(),
                "Dehumidifier".to_string(),
                crate::DehumidifierConfig {
                    equipment_id: Some(9),
                    zone_id: Some(1),
                    capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                    energy_factor: Some(2.0),
                    integrated_energy_factor: None,
                    dehumidifier_type: None,
                    fraction_served: None,
                    target_rh: Some(50.0),
                    part_load_curve_coeffs: coeffs,
                    plf_min: None,
                    off_cycle_parasitic_load_w: None,
                    min_operating_temp_c: None,
                    max_operating_temp_c: None,
                },
            )
            .unwrap()
        }

        // ── Test 1: Full load (default curve, PLR=1.0) ──────────────────
        // EnergyPlus: PLR=1.0 → PLF=1.0 → RTF=1.0. All scalars unity.
        let cfg = custom_eplus_dehumidifier_config(None);
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));
        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
        approx_eq(plr, 1.0);
        approx_eq(plf, 1.0);
        approx_eq(rtf, 1.0);

        let wr_full_load = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let rated_l_day = 70.0 * 0.473_176_5;
        approx_eq(wr_full_load, rated_l_day * 0.985_984_733_000);

        // ── Test 2: Part load, PLF=0.7 constant curve ────────────────────
        // PLF = 0.7 + 0·PLR + 0·PLR² + 0·PLR³ = 0.7 for all PLR.
        // At PLR=0.5: RTF = 0.5/0.7 ≈ 0.7143.
        // Water removal MUST scale by PLR (0.5), NOT RTF (0.7143).
        // Electric power MUST scale by RTF (0.7143).
        let cfg2 = custom_eplus_dehumidifier_config(Some([0.7, 0.0, 0.0, 0.0]));
        let mut eq2 = Dehumidifier::new(cfg2.clone());
        eq2.init(&cfg2, &env(0.53)).unwrap();

        // Turn on above max_rh, then step at mid-band (hysteresis keeps it on).
        eq2.update_control(&env(0.53));
        eq2.update_control(&env(0.50));
        let mut slots2 = ports();
        eq2.step(&env(0.50), Duration::from_secs(60), &mut slots2)
            .unwrap();

        let plr2 = eq2.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let plf2 = eq2.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf2 = eq2.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
        let wr_part = eq2.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let ep_part = eq2.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();

        approx_eq(plr2, 0.5);
        approx_eq(plf2, 0.7);
        approx_eq(rtf2, 0.5 / 0.7);

        // Now force full-load (PLR=1.0) at the same ambient conditions
        // to get the base water removal and electric power at this RH.
        // At PLR=1.0, PLF is clamped to max(0.7, 1.0)=1.0, RTF=1.0.
        eq2.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        eq2.update_control(&env(0.50));
        let mut slots_full = ports();
        eq2.step(&env(0.50), Duration::from_secs(60), &mut slots_full)
            .unwrap();
        let wr_base = eq2.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();
        let ep_base = eq2.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();

        // EnergyPlus line 858: LatentOutput = WaterRemovalMassRate * PLR
        // → water removal at part load = water removal at full load × PLR.
        approx_eq(wr_part, wr_base * plr2);
        // EnergyPlus line 855: ElectricPowerAvg = ElectricPowerOnCycle * RTF
        // → electric power at part load = electric power at full load × RTF.
        approx_eq(ep_part, ep_base * rtf2);

        // Negative control: prove the scalars differ
        // (this assertion would fail if both used the same scalar).
        assert!(
            (plr2 - rtf2).abs() > 1e-9,
            "PLR ({plr2}) and RTF ({rtf2}) must differ for the custom curve to exercise independent scalars"
        );
    }

    #[test]
    fn new_carries_the_config_zone_and_declares_no_zone_port_without_one() {
        let cfg_with_zone = config();
        let dehu = Dehumidifier::new(cfg_with_zone);
        assert_eq!(dehu.descriptor().zone, Some(ZoneId(1)));

        let cfg_without_zone = EquipmentConfig::from_typed(
            "Test Dehumidifier".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: None,
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap();
        let dehu = Dehumidifier::new(cfg_without_zone);
        assert_eq!(
            dehu.descriptor().zone,
            None,
            "new() must not fall back to a guessed zone; init() enforces the real check"
        );
        assert!(
            dehu.ports().iter().all(|p| p.zone.is_none()),
            "an unresolved dehumidifier declares no zone port"
        );
    }

    /// `init` with a config carrying no `zone_id` must fail with a typed
    /// equipment error naming the equipment, not silently keep running on a
    /// guessed zone.
    #[test]
    fn dehumidifier_init_errors_on_unresolved_zone() {
        let cfg_without_zone = EquipmentConfig::from_typed(
            "Unresolved Dehumidifier".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: None,
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap();
        let mut dehu = Dehumidifier::new(cfg_without_zone.clone());
        let err = dehu
            .init(&cfg_without_zone, &env(50.0))
            .expect_err("init must fail when the config carries no zone_id");
        let message = err.to_string();
        assert!(
            message.contains("Unresolved Dehumidifier"),
            "the error must name the equipment, got: {message}"
        );
        assert!(
            message.contains("zone_id"),
            "the error must name the unresolved zone_id, got: {message}"
        );
    }

    /// Reactive-power contract for the dehumidifier: compressor pf 0.96, Q/P =
    /// tan(acos(0.96)) at nominal voltage, REACTIVE declared, and
    /// port/CoreOutput/telemetry agree bit-for-bit. Off ⇒ Q == 0.
    #[test]
    fn dehumidifier_reactive_power_pf_and_channels_agree() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        let environment = env(0.60);
        eq.init(&cfg, &environment).unwrap();
        assert!(
            eq.descriptor()
                .core_capabilities
                .contains(hares_types::CoreCapabilities::REACTIVE),
            "dehumidifier must declare REACTIVE"
        );
        assert_eq!(eq.zip.pf, 0.96, "class default pf");
        eq.update_control(&environment);
        let mut slots = ports();
        eq.step(&environment, Duration::from_secs(60), &mut slots)
            .unwrap();

        let p_w = slots.electrical.load_power_w;
        assert!(p_w > 0.0, "dehumidifier must draw real power when running");
        let q = slots.electrical.reactive_power_var;
        let expected = p_w * 0.96_f64.acos().tan();
        assert!(
            (q - expected).abs() < 1e-6,
            "Q/P must equal tan(acos(0.96)): q={q}, expected={expected}"
        );
        assert_eq!(
            eq.core_output()
                .flows
                .reactive_power_var
                .expect("Some")
                .to_bits(),
            q.to_bits(),
            "CoreOutput Q must equal port Q"
        );
        assert_eq!(
            eq.telemetry()
                .get(tk::REACTIVE_POWER_KVAR)
                .expect("telemetry Q")
                .to_bits(),
            q.to_bits(),
            "telemetry Q must equal port Q"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("core contract must hold with REACTIVE declared");

        // Off case: RH below target ⇒ dehumidifier off ⇒ Q == 0.
        let off_env = env(0.40);
        eq.update_control(&off_env);
        let mut off_ports = ports();
        eq.step(&off_env, Duration::from_secs(60), &mut off_ports)
            .unwrap();
        assert_eq!(off_ports.electrical.reactive_power_var, 0.0, "off ⇒ Q == 0");
        assert_eq!(
            eq.core_output().flows.reactive_power_var,
            Some(0.0),
            "off ⇒ CoreOutput Q == Some(0.0)"
        );
    }

    /// Rule R1 regression: the power factor affects only Q. Twin instances -
    /// one with the class pf 0.96, one with a constant-power sidecar override
    /// (pf 0 sentinel) - must produce bit-identical real power at every step
    /// and voltage.
    #[test]
    fn dehumidifier_real_power_follows_the_row_and_reactive_follows_pf() {
        let config_pf = config();
        let mut config_nopf = config_pf.clone();
        config_nopf.zip = Some(hares_physics::zip::ZipLoad::constant_power());

        let mut eq_pf = Dehumidifier::new(config_pf.clone());
        let mut eq_nopf = Dehumidifier::new(config_nopf.clone());
        let mut environment = env(0.60);
        eq_pf.init(&config_pf, &environment).unwrap();
        eq_nopf.init(&config_nopf, &environment).unwrap();

        let mut any_reactive = false;
        for (i, v) in [1.0, 0.95, 1.05, 1.0, 0.9, 1.1].iter().enumerate() {
            environment.grid.voltage_pu = *v;
            eq_pf.update_control(&environment);
            eq_nopf.update_control(&environment);
            let mut ports_pf = ports();
            let mut ports_nopf = ports();
            eq_pf
                .step(&environment, Duration::from_secs(60), &mut ports_pf)
                .unwrap();
            eq_nopf
                .step(&environment, Duration::from_secs(60), &mut ports_nopf)
                .unwrap();
            // The recorded deep-sag decision: the pf twin's on-cycle draw
            // evaluates its row's real polynomial at the ACTUAL bus
            // voltage, so the twins agree bitwise at the reference voltage
            // (the exact identity) and the row's response leaves the
            // constant-power twin's flat line off it.
            if *v == 1.0 {
                assert_eq!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): at the reference voltage the twins must agree bitwise"
                );
            } else {
                assert_ne!(
                    ports_pf.electrical.load_power_w.to_bits(),
                    ports_nopf.electrical.load_power_w.to_bits(),
                    "step {i} (v={v}): the row-governed draw must leave the \
                     constant-power twin's flat line"
                );
            }
            assert_eq!(
                ports_nopf.electrical.reactive_power_var, 0.0,
                "pf-0 twin must produce zero reactive power"
            );
            if ports_pf.electrical.reactive_power_var != 0.0 {
                any_reactive = true;
            }
            environment.current_time += ChronoDuration::minutes(1);
        }
        assert!(
            any_reactive,
            "the pf 0.96 twin must produce reactive power while running"
        );
    }

    /// Evaluate PLF curve with known coefficients [0.5, 0.5, 0.0, 0.0]
    /// (PLF = 0.5 + 0.5·PLR) at PLR = 0.25, 0.50, 0.75, 1.0. Verify
    /// RTF = PLR / PLF and derated electric power = rated_power_on · RTF,
    /// and water removal scales by PLR independently.
    ///
    /// Uses `plf_min = 0.0` so the lower clamp does not interfere with
    /// PLR < 0.7 test points.
    #[test]
    fn plf_curve_known_coeffs_at_plr_points() {
        fn custom_config(coeffs: Option<[f64; 4]>, plf_min: Option<f64>) -> EquipmentConfig {
            EquipmentConfig::from_typed(
                "PLF Test".to_string(),
                "Dehumidifier".to_string(),
                crate::DehumidifierConfig {
                    equipment_id: Some(9),
                    zone_id: Some(1),
                    capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                    energy_factor: Some(2.0),
                    integrated_energy_factor: None,
                    dehumidifier_type: None,
                    fraction_served: None,
                    target_rh: Some(50.0),
                    part_load_curve_coeffs: coeffs,
                    plf_min,
                    off_cycle_parasitic_load_w: None,
                    min_operating_temp_c: None,
                    max_operating_temp_c: None,
                },
            )
            .unwrap()
        }

        // PLF = 0.5 + 0.5·PLR (quadratic via cubic with C2=C3=0).
        let coeffs = [0.5, 0.5, 0.0, 0.0];

        // target_rh=0.50 → min_rh=0.4875, max_rh=0.5125, deadband=0.025.
        // PLR = (zone_rh - 0.4875) / 0.025

        let test_points: [(f64, f64, f64); 4] = [
            // (zone_rh, expected_plr, expected_plf)
            // PLR=0.25: rh = 0.4875 + 0.25*0.025 = 0.49375
            (0.49375, 0.25, 0.5 + 0.5 * 0.25),
            // PLR=0.50: rh = 0.4875 + 0.50*0.025 = 0.50000
            (0.50, 0.50, 0.5 + 0.5 * 0.50),
            // PLR=0.75: rh = 0.4875 + 0.75*0.025 = 0.50625
            (0.50625, 0.75, 0.5 + 0.5 * 0.75),
            // PLR=1.00: rh = 0.4875 + 1.00*0.025 = 0.51250
            // PLF = 0.5+0.5=1.0, clamped to [max(0.0, 1.0), 1.0] = [1.0, 1.0] → 1.0
            (0.5125, 1.0, 1.0),
        ];

        for (i, &(zone_rh, expected_plr, expected_plf)) in test_points.iter().enumerate() {
            let cfg = custom_config(Some(coeffs), Some(0.0));
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(zone_rh)).unwrap();

            // Turn on by stepping above max_rh, then run at target.
            eq.update_control(&env(0.53));
            eq.update_control(&env(zone_rh));
            let mut slots = ports();
            eq.step(&env(zone_rh), Duration::from_secs(60), &mut slots)
                .unwrap();

            let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
            let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
            let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();
            let ep_part = eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
            let wr_part = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();

            approx_eq(plr, expected_plr);
            approx_eq(plf, expected_plf);

            let expected_rtf = (plr / plf).clamp(0.0, 1.0);
            approx_eq(rtf, expected_rtf);

            // Force full-load at same ambient to get base power / water removal.
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Cooling,
            })
            .unwrap();
            eq.update_control(&env(zone_rh));
            let mut slots_full = ports();
            eq.step(&env(zone_rh), Duration::from_secs(60), &mut slots_full)
                .unwrap();
            let ep_base = eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
            let wr_base = eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap();

            // Electric power scales by RTF (EnergyPlus line 855).
            approx_eq(ep_part, ep_base * rtf);
            // Water removal scales by PLR (EnergyPlus line 858).
            approx_eq(wr_part, wr_base * plr);

            assert!(
                ep_part > 0.0,
                "point {i} (PLR={expected_plr}): electric power must be > 0"
            );
            assert!(
                wr_part > 0.0,
                "point {i} (PLR={expected_plr}): water removal must be > 0"
            );
        }
    }

    /// The default PLF curve is the OpenStudio-HPXML linear form
    /// `PLF = 0.90 + 0.10 * PLR`, so at part load RTF = PLR / PLF exceeds PLR
    /// (a cycling penalty). At PLR = 0.75, PLF = 0.975 and RTF = 0.769230...
    #[test]
    fn plf_curve_default_is_the_hpxml_linear_form() {
        let cfg = config(); // part_load_curve_coeffs: None -> OpenStudio-HPXML default
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.53)).unwrap();

        eq.update_control(&env(0.53));
        eq.update_control(&env(0.50625));
        let mut slots = ports();
        eq.step(&env(0.50625), Duration::from_secs(60), &mut slots)
            .unwrap();

        let plr = eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap();
        let plf = eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap();
        let rtf = eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap();

        approx_eq(plr, 0.75);
        approx_eq(plf, 0.975);
        approx_eq(rtf, 0.75 / 0.975);
        assert!(
            rtf > plr,
            "cycling loss must make RTF exceed PLR at part load"
        );
    }

    /// A dehumidifier config with an integrated-energy-factor-only rating.
    fn ief_config(
        name: &str,
        capacity_liters_per_day: Option<f64>,
        integrated_energy_factor: f64,
        dehumidifier_type: Option<crate::DehumidifierType>,
    ) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            name.to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: Some(1),
                capacity_liters_per_day,
                energy_factor: None,
                integrated_energy_factor: Some(integrated_energy_factor),
                dehumidifier_type,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap()
    }

    fn resolved_param(eq: &Dehumidifier, name: &str) -> f64 {
        eq.resolved_parameters()
            .into_iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("resolved parameter '{name}' must be published"))
            .value
    }

    /// Step a unit at a fixed dry-bulb/RH and return the delivered water
    /// removal and electric power.
    fn step_at(eq: &mut Dehumidifier, cfg: &EquipmentConfig, temp_c: f64, rh: f64) -> (f64, f64) {
        let env = env_with_temp(temp_c, rh);
        eq.init(cfg, &env).unwrap();
        eq.update_control(&env);
        let mut slots = ports();
        eq.step(&env, Duration::from_secs(60), &mut slots).unwrap();
        (
            eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap(),
            eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap(),
        )
    }

    /// A portable IEF-only rating converts from its 10 CFR 430 Appendix X1
    /// 65 F test condition to the AHAM 80 F rated capacity and energy factor
    /// (OpenStudio-HPXML `convert_dehumidifier_ief_to_ef`). Stepping at the
    /// 65 F test condition then recovers the stated capacity and IEF exactly.
    #[test]
    fn portable_ief_converts_to_aham_rated_values_and_round_trips() {
        let cap_l_day = 40.0 * 0.473_176_473;
        let cfg = ief_config(
            "Portable IEF",
            Some(cap_l_day),
            1.5,
            Some(crate::DehumidifierType::Portable),
        );
        let mut eq = Dehumidifier::new(cfg.clone());
        let (water_l_day, power_w) = step_at(&mut eq, &cfg, IEF_PORTABLE_RATING_DB_C, 0.60);

        approx_eq(
            resolved_param(&eq, "rated_water_removal_l_day"),
            29.130_780_404_836,
        );
        approx_eq(
            resolved_param(&eq, "rated_energy_factor_l_kwh"),
            1.928_533_472_829,
        );
        approx_eq(water_l_day, cap_l_day);
        let energy_kwh_per_day = power_w * 24.0 / 1000.0;
        approx_eq(water_l_day / energy_kwh_per_day, 1.5);
    }

    /// A whole-home IEF-only rating converts from its 10 CFR 430 Appendix X1
    /// 73 F test condition and round-trips at that condition.
    #[test]
    fn whole_home_ief_converts_to_aham_rated_values_and_round_trips() {
        let cap_l_day = 40.0 * 0.473_176_473;
        let cfg = ief_config(
            "Whole-Home IEF",
            Some(cap_l_day),
            1.5,
            Some(crate::DehumidifierType::WholeHome),
        );
        let mut eq = Dehumidifier::new(cfg.clone());
        let (water_l_day, power_w) = step_at(&mut eq, &cfg, IEF_WHOLE_HOME_RATING_DB_C, 0.60);

        approx_eq(
            resolved_param(&eq, "rated_water_removal_l_day"),
            22.775_662_903_312,
        );
        approx_eq(
            resolved_param(&eq, "rated_energy_factor_l_kwh"),
            1.668_635_360_845,
        );
        approx_eq(water_l_day, cap_l_day);
        let energy_kwh_per_day = power_w * 24.0 / 1000.0;
        approx_eq(water_l_day / energy_kwh_per_day, 1.5);
    }

    /// An IEF-only rating without a stated capacity keeps the unscaled 30
    /// L/day programmatic default (the IEF test condition scales only a
    /// stated capacity).
    #[test]
    fn ief_without_capacity_keeps_the_default_rated_capacity() {
        let cfg = ief_config(
            "IEF No Capacity",
            None,
            1.5,
            Some(crate::DehumidifierType::Portable),
        );
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        approx_eq(resolved_param(&eq, "rated_water_removal_l_day"), 30.0);
        approx_eq(
            resolved_param(&eq, "rated_energy_factor_l_kwh"),
            1.928_533_472_829,
        );
    }

    #[test]
    fn ief_does_not_infer_an_off_cycle_parasitic_load() {
        let cfg = ief_config(
            "IEF Without Parasitic",
            Some(18.9),
            1.5,
            Some(crate::DehumidifierType::Portable),
        );
        let mut eq = Dehumidifier::new(cfg.clone());
        let environment = env(0.40);
        eq.init(&cfg, &environment).unwrap();
        assert_eq!(eq.update_control(&environment), OperatingMode::Off);
        let mut slots = ports();
        eq.step(&environment, Duration::from_secs(60), &mut slots)
            .unwrap();
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(0.0));
        assert_eq!(slots.electrical.load_power_w, 0.0);
    }

    #[test]
    fn ief_conversion_emits_no_unsupported_rating_warning() {
        let cfg = ief_config(
            "Supported IEF",
            Some(18.9),
            1.5,
            Some(crate::DehumidifierType::Portable),
        );
        let capture = crate::tracing_capture::WarningCapture::new("not supported");
        {
            let _guard = capture.install();
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.60)).unwrap();
        }
        assert_eq!(
            capture.count(),
            0,
            "a supported IEF conversion must not emit the obsolete unsupported-rating warning"
        );
    }

    /// An IEF-only rating with no product class cannot be converted: the
    /// config validation fails closed naming `dehumidifier_type`, and init
    /// refuses the same state.
    #[test]
    fn ief_without_type_fails_closed() {
        let cfg = ief_config("IEF No Type", Some(18.9), 1.5, None);
        let typed: crate::DehumidifierConfig = cfg.typed().unwrap();
        let err = typed
            .validate()
            .expect_err("IEF without a dehumidifier_type must fail validation");
        assert!(
            err.to_string().contains("dehumidifier_type"),
            "the validation error must name dehumidifier_type, got: {err}"
        );

        let mut eq = Dehumidifier::new(cfg.clone());
        assert!(
            eq.init(&cfg, &env(0.60)).is_err(),
            "init must fail closed on an IEF-only rating with no product class"
        );
    }

    /// Providing both `energy_factor` and `integrated_energy_factor`
    /// must use `energy_factor` and ignore `integrated_energy_factor`.
    ///
    /// If IEF=3.0 were erroneously used, power would be ~460 W at rated
    /// conditions. With EF=2.0 correctly selected, power is ~690 W - matching
    /// a control dehumidifier with EF=2.0 and no IEF.
    #[test]
    fn both_ef_and_ief_uses_ef() {
        let cfg_both = EquipmentConfig::from_typed(
            "Both EF+IEF Test".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: Some(1),
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: Some(3.0),
                dehumidifier_type: None,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap();
        let cfg_ef_only = EquipmentConfig::from_typed(
            "EF-only Control".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: Some(1),
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: None,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap();

        let mut eq_both = Dehumidifier::new(cfg_both.clone());
        eq_both.init(&cfg_both, &env(0.60)).unwrap();
        eq_both.update_control(&env(0.60));
        let mut slots_both = ports();
        eq_both
            .step(&env(0.60), Duration::from_secs(60), &mut slots_both)
            .unwrap();
        let power_both = eq_both.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();

        let mut eq_ef = Dehumidifier::new(cfg_ef_only.clone());
        eq_ef.init(&cfg_ef_only, &env(0.60)).unwrap();
        eq_ef.update_control(&env(0.60));
        let mut slots_ef = ports();
        eq_ef
            .step(&env(0.60), Duration::from_secs(60), &mut slots_ef)
            .unwrap();
        let power_ef = eq_ef.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();

        approx_eq(power_both, power_ef);
    }

    // ── Off-cycle parasitic load tests ────────────────────────────────────

    fn config_with_parasitic(parasitic: Option<f64>) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Parasitic Test".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: Some(1),
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served: None,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: parasitic,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn off_with_parasitic_yields_nonzero_power() {
        let cfg = config_with_parasitic(Some(5.0));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        let mut slots = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots)
            .unwrap();

        assert_eq!(eq.update_control(&env(0.40)), OperatingMode::Off);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(5.0));
        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::LATENT_REMOVAL_W), Some(0.0));
        // Parasitic load becomes sensible heat in the zone.
        assert_eq!(eq.telemetry().get(tk::SENSIBLE_GAIN_W), Some(5.0));
        assert_eq!(slots.electrical.load_power_w, 5.0);
        // Parasitic power is reflected in the thermal port as sensible gain.
        assert_eq!(slots.thermal[0].sensible_gain_w, 5.0);
        assert_eq!(slots.thermal[0].latent_gain_w, 0.0);
    }

    #[test]
    fn on_with_parasitic_no_double_count() {
        // At full load (PLR=1.0, RTF=1.0), the parasitic must not be
        // double-counted: on-cycle power already includes parasitic
        // implicitly through the energy factor.
        let cfg_parasitic = config_with_parasitic(Some(5.0));
        let mut eq_parasitic = Dehumidifier::new(cfg_parasitic.clone());
        eq_parasitic.init(&cfg_parasitic, &env(0.60)).unwrap();
        eq_parasitic.update_control(&env(0.60));
        let mut slots_p = ports();
        eq_parasitic
            .step(&env(0.60), Duration::from_secs(60), &mut slots_p)
            .unwrap();

        let cfg_none = config_with_parasitic(None);
        let mut eq_none = Dehumidifier::new(cfg_none.clone());
        eq_none.init(&cfg_none, &env(0.60)).unwrap();
        eq_none.update_control(&env(0.60));
        let mut slots_n = ports();
        eq_none
            .step(&env(0.60), Duration::from_secs(60), &mut slots_n)
            .unwrap();

        // At full load (RTF=1.0): electric_power_w = on_power * 1.0 + parasitic * 0.0.
        // Both instances must produce the same electric power.
        let power_parasitic = eq_parasitic.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
        let power_none = eq_none.telemetry().get(tk::ELECTRIC_POWER_W).unwrap();
        approx_eq(power_parasitic, power_none);
        // EnergyPlus ZoneDehumidifier.cc:901: reported parasitic power is
        // (1 - RTF) * configured load - zero at full load (RTF = 1.0), not
        // the configured nameplate value.
        assert_eq!(
            eq_parasitic.telemetry().get(tk::PARASITIC_ELECTRIC_W),
            Some(0.0)
        );
    }

    #[test]
    fn off_without_parasitic_returns_zero_power() {
        let cfg = config_with_parasitic(None);
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        let mut slots = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots)
            .unwrap();

        assert_eq!(eq.update_control(&env(0.40)), OperatingMode::Off);
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::SENSIBLE_GAIN_W), Some(0.0));
        assert_eq!(slots.electrical.load_power_w, 0.0);
    }

    #[test]
    fn parasitic_telemetry_field_is_present() {
        let cfg = config_with_parasitic(Some(5.0));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();

        let mut slots = ports();
        eq.step(&env(0.40), Duration::from_secs(60), &mut slots)
            .unwrap();

        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(5.0));
    }

    // ── Temperature lockout tests ──────────────────────────────────────────

    /// Inlet air temperature below the minimum operating temperature forces
    /// `is_on = false` even when RH is above the deadband upper threshold.
    /// EnergyPlus ZoneDehumidifier.cc:687-688: `InletAirTemp < MinInletAirTemp`
    /// disables the unit.
    #[test]
    fn temp_below_min_operating_forces_is_on_false() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env_with_temp(5.0, 0.60)).unwrap();

        // 5°C is below the default min_operating_temp_c of 10.0°C.
        // RH=0.60 is above max_rh=0.5125, so normally the unit would run.
        let mode = eq.update_control(&env_with_temp(5.0, 0.60));
        assert_eq!(mode, OperatingMode::Off, "unit must be off below min temp");
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(0.0));

        let mut slots = ports();
        eq.step(
            &env_with_temp(5.0, 0.60),
            Duration::from_secs(60),
            &mut slots,
        )
        .unwrap();
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::TEMPERATURE_LOCKOUT), Some(1.0));
        assert!(eq.telemetry().get(tk::INLET_AIR_TEMP_C).unwrap() > 0.0);
    }

    /// Inlet air temperature above the maximum operating temperature forces
    /// `is_on = false`.
    #[test]
    fn temp_above_max_operating_forces_is_on_false() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env_with_temp(40.1, 0.60)).unwrap();

        // 40.1 C is above the default max_operating_temp_c of 40.0 C.
        let mode = eq.update_control(&env_with_temp(40.1, 0.60));
        assert_eq!(mode, OperatingMode::Off, "unit must be off above max temp");
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(0.0));

        let mut slots = ports();
        eq.step(
            &env_with_temp(40.1, 0.60),
            Duration::from_secs(60),
            &mut slots,
        )
        .unwrap();
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::TEMPERATURE_LOCKOUT), Some(1.0));
    }

    /// Inlet air temperature within the operating range allows normal
    /// dehumidifier operation when RH is above the deadband.
    #[test]
    fn temp_within_operating_range_allows_normal_operation() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env_with_temp(25.0, 0.60)).unwrap();

        // 25 C is within the default [10.0, 40.0] C range.
        let mode = eq.update_control(&env_with_temp(25.0, 0.60));
        assert_eq!(
            mode,
            OperatingMode::Cooling,
            "unit must run within operating temp range"
        );

        let mut slots = ports();
        eq.step(
            &env_with_temp(25.0, 0.60),
            Duration::from_secs(60),
            &mut slots,
        )
        .unwrap();
        assert!(eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap() > 0.0);
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(1.0));
        assert_eq!(eq.telemetry().get(tk::TEMPERATURE_LOCKOUT), Some(0.0));
    }

    /// Explicit null minimum and maximum operating temperatures disable both
    /// lockouts, so humidity control still runs outside the default band.
    #[test]
    fn explicit_null_operating_limits_disable_lockout() {
        let cfg = with_operating_limits(&config(), Some(None), Some(None));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();

        // At 5°C (well below typical lockout thresholds), the unit must still
        // run when RH is high because the lockout is disabled.
        let mode = eq.update_control(&env_with_temp(5.0, 0.60));
        assert_eq!(
            mode,
            OperatingMode::Cooling,
            "unit must run at 5°C when lockout is disabled"
        );

        let mut slots = ports();
        eq.step(
            &env_with_temp(5.0, 0.60),
            Duration::from_secs(60),
            &mut slots,
        )
        .unwrap();
        assert!(eq.telemetry().get(tk::ELECTRIC_POWER_W).unwrap() > 0.0);
        assert_eq!(eq.telemetry().get(tk::IS_ON), Some(1.0));
        assert_eq!(eq.telemetry().get(tk::TEMPERATURE_LOCKOUT), Some(0.0));
    }

    /// Reinitializing with a different operating-limit config applies the new
    /// state rather than retaining the previous limit.
    #[test]
    fn reinit_applies_the_configured_operating_limits() {
        let disabled = with_operating_limits(&config(), Some(None), Some(None));
        let mut eq = Dehumidifier::new(disabled.clone());
        eq.init(&disabled, &env(0.60)).unwrap();
        assert_eq!(
            eq.update_control(&env_with_temp(5.0, 0.60)),
            OperatingMode::Cooling,
            "the disabled config must run below the default minimum"
        );

        let defaulted = config();
        eq.init(&defaulted, &env(0.60)).unwrap();
        assert_eq!(
            eq.update_control(&env_with_temp(5.0, 0.60)),
            OperatingMode::Off,
            "reinitializing with the default config must re-enable the lockout"
        );
    }

    /// The dehumidifier's draw blends two responses: the on-cycle compressor
    /// draw evaluates the unit row at the bus voltage (the deep-sag entry),
    /// while the off-cycle parasitic (standby electronics, controls,
    /// crankcase heat) is added outside that response (EnergyPlus
    /// ZoneDehumidifier.cc:852, 880-886 applies it to the off-cycle fraction
    /// unscaled). The unit therefore needs an assembled base: un-scaling the
    /// blend through the compressor row publishes the row's 1.145 at 0.5 pu
    /// for a moment whose true response is (a x 1.145 + b) / (a + b). The
    /// fixture runs a partial-load on-cycle moment at RH 0.50 (plr 0.5, rtf
    /// 0.5 / 0.95 with the default PLF curve) beside a 30 W parasitic.
    #[test]
    fn part_load_moment_reports_the_assembled_blend_not_the_compressor_row() {
        let make_cfg = || {
            let mut typed = config()
                .typed::<crate::DehumidifierConfig>()
                .expect("dehumidifier config")
                .clone();
            typed.off_cycle_parasitic_load_w = Some(30.0);
            EquipmentConfig::from_typed(
                "Test Dehumidifier".to_string(),
                "Dehumidifier".to_string(),
                typed,
            )
            .expect("config")
        };
        // Off then on at high RH, then a partial-load step at RH 0.50 keeps
        // the humidistat on: the step's draw blends the on-cycle compressor
        // and the off-cycle parasitic.
        let run = |voltage_pu: f64| -> Dehumidifier {
            let cfg = make_cfg();
            let mut eq = Dehumidifier::new(cfg.clone());
            let mut hi = env(0.52);
            hi.grid.voltage_pu = voltage_pu;
            eq.init(&cfg, &hi).unwrap();
            let mut slots = ports();
            eq.update_control(&hi);
            eq.step(&hi, Duration::from_secs(60), &mut slots).unwrap();
            let mut partial = env(0.50);
            partial.grid.voltage_pu = voltage_pu;
            eq.update_control(&partial);
            let mut slots = ports();
            eq.step(&partial, Duration::from_secs(60), &mut slots)
                .unwrap();
            eq
        };
        let draw = |eq: &Dehumidifier| match eq.core_output().flows.electric_w {
            Some(hares_types::ElectricPower::Consumption(w)) => w,
            other => panic!("fixture: the unit must report its draw, got {other:?}"),
        };

        let nominal_unit = run(1.0);
        let sag_unit = run(0.5);
        let nominal_w = draw(&nominal_unit);
        let parasitic_w = nominal_unit
            .telemetry()
            .get(tk::PARASITIC_ELECTRIC_W)
            .expect("parasitic telemetry");
        let on_cycle_w = nominal_w - parasitic_w;
        assert!(on_cycle_w > 0.0, "fixture: the compressor must run");
        assert!(
            parasitic_w > 0.0,
            "fixture: the moment must carry the off-cycle parasitic share"
        );

        // At the reference voltage every multiplier is exactly 1.0, so the
        // step's draw is the sum of both components' reference draws: the
        // base the aggregate must divide by.
        let reported_nominal = sag_unit
            .nominal_electric_draw_w()
            .expect("the unit's draw composes two responses, so it must report a base");
        assert!(
            (reported_nominal - nominal_w).abs() < 1e-6 * nominal_w,
            "the reported nominal draw must be the two components' reference \
             draw {nominal_w}, got {reported_nominal}"
        );

        // The hand computation: the on-cycle share follows the cooling row
        // (1.6 x 0.25 - 2.69 x 0.5 + 2.09 = 1.145 at 0.5 pu), the parasitic
        // share is voltage-invariant.
        let row_multiplier: f64 = 1.6 * 0.25 - 2.69 * 0.5 + 2.09;
        assert!((row_multiplier - 1.145).abs() < 1e-12, "hand");
        let expected_response = (on_cycle_w * row_multiplier + parasitic_w) / nominal_w;
        let response = draw(&sag_unit) / reported_nominal;
        assert!(
            (response - expected_response).abs() < 1e-9,
            "the assembled response must be the blend {expected_response} \
             (on-cycle share at the row, parasitic share flat), got {response}"
        );
        assert!(
            (response - row_multiplier).abs() > 1e-3,
            "the response must not be the compressor row alone: the parasitic \
             share it never scaled flattens the blend"
        );
    }

    /// The dehumidifier has no preparation pass: a forced override active
    /// during preparation must not latch the humidistat state, so a release
    /// before the committing pass evaluates hysteresis against the committed
    /// pre-step `is_on` rather than a Step 1c latch.
    #[test]
    fn prepare_control_does_not_latch_the_override_hysteresis_state() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.40)).unwrap();
        assert!(!eq.is_on, "the unit starts off below the deadband");

        // A forced-on override is active during the preparation pass.
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        eq.prepare_control(&env(0.50));
        assert!(
            !eq.is_on,
            "preparation must not latch the override's forced-on state"
        );

        // The override releases before the committing pass, with RH inside
        // the deadband. Hysteresis must read the committed pre-step `is_on`
        // (off), so the unit stays off rather than latching on.
        eq.apply_control(&ControlSignal::ModeOverrideRelease)
            .unwrap();
        assert_eq!(eq.update_control(&env(0.50)), OperatingMode::Off);
        assert!(
            !eq.is_on,
            "hysteresis must hold the committed pre-step off state inside the band"
        );
    }

    // ── Thermodynamic cutoff, non-finite fail-closed, and operating bounds ──

    /// A full-override dehumidifier with an optional off-cycle parasitic load
    /// and served-load fraction, for the cutoff and failure tests.
    fn cutoff_config(parasitic_w: Option<f64>, fraction_served: Option<f64>) -> EquipmentConfig {
        EquipmentConfig::from_typed(
            "Cutoff Test".to_string(),
            "Dehumidifier".to_string(),
            crate::DehumidifierConfig {
                equipment_id: Some(9),
                zone_id: Some(1),
                capacity_liters_per_day: Some(70.0 * 0.473_176_5),
                energy_factor: Some(2.0),
                integrated_energy_factor: None,
                dehumidifier_type: None,
                fraction_served,
                target_rh: Some(50.0),
                part_load_curve_coeffs: None,
                plf_min: None,
                off_cycle_parasitic_load_w: parasitic_w,
                min_operating_temp_c: None,
                max_operating_temp_c: None,
            },
        )
        .unwrap()
    }

    fn count_curve_cutoff_warnings<F: FnOnce()>(f: F) -> usize {
        let capture = crate::tracing_capture::WarningCapture::new("curve output non-positive");
        {
            let _guard = capture.install();
            f();
        }
        capture.count()
    }

    /// A finite non-positive water-removal curve (14 C / 35 % RH under the raw
    /// Winkler map) is the thermodynamic cutoff: no moisture, no latent load,
    /// zero PLR/RTF, PLF 1.0, and the off-cycle parasitic preserved. The unit
    /// stays on (`is_on` untouched) so the humidistat hysteresis survives, and
    /// the published mode is `Standby`, which `validate_core_contract` accepts.
    #[test]
    fn nonpositive_water_removal_curve_cuts_off_cleanly() {
        let cfg = cutoff_config(Some(5.0), None);
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        let cold = env_with_temp(14.0, 0.35);
        assert_eq!(eq.update_control(&cold), OperatingMode::Cooling);

        let mut slots = ports();
        eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();

        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::LATENT_REMOVAL_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PART_LOAD_RATIO), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PART_LOAD_FACTOR), Some(1.0));
        assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(5.0));
        assert_eq!(eq.telemetry().get(tk::SENSIBLE_GAIN_W), Some(5.0));
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(5.0));
        assert_eq!(slots.electrical.load_power_w, 5.0);
        assert_eq!(slots.thermal[0].sensible_gain_w, 5.0);
        assert_eq!(slots.thermal[0].latent_gain_w, 0.0);
        assert_eq!(slots.humidity[0].moisture_mass_flow_kg_s, 0.0);
        assert!(eq.is_on, "the cutoff must not latch is_on off");
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::Standby),
            "an off-cycle step drawing the parasitic is Standby"
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("the cutoff output must satisfy the core contract");
    }

    #[test]
    fn nonpositive_curve_cutoff_preserves_humidistat_hysteresis() {
        let mut typed = cutoff_config(Some(5.0), None)
            .typed::<crate::DehumidifierConfig>()
            .expect("dehumidifier config")
            .clone();
        typed.target_rh = Some(30.0);
        let cfg = EquipmentConfig::from_typed(
            "Cutoff Hysteresis".to_string(),
            "Dehumidifier".to_string(),
            typed,
        )
        .expect("config");
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        let warm = env(0.35);
        let cold = env_with_temp(14.0, 0.35);

        assert_eq!(eq.update_control(&warm), OperatingMode::Cooling);
        assert_eq!(eq.update_control(&cold), OperatingMode::Cooling);
        let mut slots = ports();
        eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();
        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_canonical_zero_latent(&eq);
        assert!(eq.is_on);

        assert_eq!(eq.update_control(&warm), OperatingMode::Cooling);
        let mut slots = ports();
        eq.step(&warm, Duration::from_secs(60), &mut slots).unwrap();
        assert!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY).unwrap() > 0.0);
    }

    /// A finite non-positive energy-factor curve (45 C / 10 % RH) is the same
    /// thermodynamic cutoff. The default 40 C operating bound is disabled so
    /// the curve, not the lockout, is what shuts the unit off.
    #[test]
    fn nonpositive_energy_factor_curve_cuts_off_cleanly() {
        let cfg = with_operating_limits(&cutoff_config(Some(5.0), None), None, Some(None));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        let hot = env_with_temp(45.0, 0.10);
        assert_eq!(eq.update_control(&hot), OperatingMode::Cooling);

        let mut slots = ports();
        eq.step(&hot, Duration::from_secs(60), &mut slots).unwrap();

        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::LATENT_REMOVAL_W), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(5.0));
        assert_eq!(eq.telemetry().get(tk::SENSIBLE_GAIN_W), Some(5.0));
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("the cutoff output must satisfy the core contract");
    }

    /// A zero served-load fraction returns the same inactive face without a
    /// curve warning: the config, not a non-positive curve, forced the shutoff.
    #[test]
    fn zero_served_load_cuts_off_without_a_curve_warning() {
        let cfg = cutoff_config(Some(5.0), Some(0.0));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));

        let warning_count = count_curve_cutoff_warnings(|| {
            let mut slots = ports();
            eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
                .unwrap();
        });
        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(5.0));
        assert_eq!(
            warning_count, 0,
            "a zero served load is not a non-positive curve shutoff"
        );
    }

    /// A zero-parasitic cutoff still publishes a contract-valid mode: the
    /// active override with zero flow resolves to `Standby`.
    #[test]
    fn zero_parasitic_cutoff_publishes_standby() {
        let cfg = cutoff_config(None, None);
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        let cold = env_with_temp(14.0, 0.35);
        eq.update_control(&cold);

        let mut slots = ports();
        eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();

        assert_eq!(eq.telemetry().get(tk::ELECTRIC_POWER_W), Some(0.0));
        assert_eq!(
            eq.core_output().state.operating_mode,
            Some(OperatingMode::Standby)
        );
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("a zero-power cutoff must still satisfy the core contract");
    }

    /// The one-shot warning fires once per init across repeated shutoff steps,
    /// and a re-init resets it.
    #[test]
    fn nonpositive_curve_cutoff_warns_once_per_init() {
        let cfg = cutoff_config(Some(5.0), None);
        let cold = env_with_temp(14.0, 0.35);
        let shut_off_repeatedly = |eq: &mut Dehumidifier| {
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Cooling,
            })
            .unwrap();
            eq.update_control(&cold);
            for _ in 0..3 {
                let mut slots = ports();
                eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();
            }
        };

        let warning_count = count_curve_cutoff_warnings(|| {
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.60)).unwrap();
            shut_off_repeatedly(&mut eq);
            // A re-init resets the transient one-shot flag.
            eq.init(&cfg, &env(0.60)).unwrap();
            shut_off_repeatedly(&mut eq);
        });
        assert_eq!(
            warning_count, 2,
            "one warning per init across repeated shutoff steps"
        );
    }

    /// Restoring state via `load_state` resets the transient one-shot curve
    /// cutoff warning latch so a restored unit still surfaces the shutoff once.
    #[test]
    fn load_state_resets_nonpositive_curve_cutoff_warning_latch() {
        let cfg = cutoff_config(Some(5.0), None);
        let cold = env_with_temp(14.0, 0.35);
        let warning_count = count_curve_cutoff_warnings(|| {
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.60)).unwrap();
            eq.apply_control(&ControlSignal::ModeOverride {
                mode: OperatingMode::Cooling,
            })
            .unwrap();
            eq.update_control(&cold);
            let saved = eq.save_state().unwrap();

            for _ in 0..2 {
                let mut slots = ports();
                eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();
            }

            // Restore onto the already-initialized unit without calling init.
            eq.load_state(&saved).unwrap();
            eq.update_control(&cold);
            for _ in 0..2 {
                let mut slots = ports();
                eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();
            }
        });
        assert_eq!(
            warning_count, 2,
            "load_state must reset the one-shot warning latch so the cutoff warns once after restore"
        );
    }

    /// A direct `step()` on a de-energized bus zeroes water removal and latent
    /// load as well as electric and sensible power even if `update_control()`
    /// was not called first.
    #[test]
    fn direct_step_during_grid_outage_zeroes_moisture_and_latent_removal() {
        let cfg = config_with_parasitic(Some(5.0));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        assert_eq!(eq.update_control(&env(0.60)), OperatingMode::Cooling);

        let mut env_outage = env(0.60);
        env_outage.grid.voltage_pu = 0.0;
        let mut slots = ports();
        eq.step(&env_outage, Duration::from_secs(60), &mut slots)
            .unwrap();

        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(slots.thermal[0].latent_gain_w, 0.0);
        assert_eq!(slots.humidity[0].moisture_mass_flow_kg_s, 0.0);
        assert_eq!(eq.telemetry().get(tk::WATER_REMOVAL_L_DAY), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PART_LOAD_RATIO), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::RUNTIME_FRACTION), Some(0.0));
        assert_eq!(eq.telemetry().get(tk::PARASITIC_ELECTRIC_W), Some(0.0));
        assert_canonical_zero_latent(&eq);
        hares_types::validate_core_contract(eq.descriptor(), eq.core_output(), &mut Vec::new())
            .expect("zeroed outage step must satisfy the core contract");
    }

    fn assert_step_fails_closed(
        eq: &mut Dehumidifier,
        environment: &EnvironmentState,
        expected_check: &str,
    ) {
        let mut slots = ports();
        let err = eq
            .step(environment, Duration::from_secs(60), &mut slots)
            .expect_err("a non-finite input must fail closed");
        match err {
            hares_types::HaresError::InvariantViolation { check_name, .. } => {
                assert_eq!(check_name, expected_check);
            }
            other => panic!("expected InvariantViolation, got {other:?}"),
        }
        assert_eq!(slots.electrical.load_power_w, 0.0);
        assert_eq!(slots.thermal[0].sensible_gain_w, 0.0);
        assert_eq!(slots.thermal[0].latent_gain_w, 0.0);
        assert_eq!(slots.humidity[0].moisture_mass_flow_kg_s, 0.0);
        assert!(
            eq.core_output().flows.electric_w.is_none(),
            "a failed step must not commit a core output"
        );
        assert!(
            eq.core_output().flows.latent_cooling_w.is_none(),
            "a failed step must not commit a latent cooling flow"
        );
        assert_eq!(eq.nominal_electric_draw_w(), None);
        assert_eq!(
            eq.accumulated_water_removal_l, 0.0,
            "a failed step must not accumulate removed water"
        );
    }

    #[test]
    fn non_finite_zone_temperature_fails_closed() {
        for temperature_c in [f64::NAN, f64::INFINITY] {
            let cfg = config();
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.60)).unwrap();
            let mut environment = env(0.60);
            environment.zones[0].temperature_c = temperature_c;
            assert_step_fails_closed(&mut eq, &environment, "dehumidifier_zone_temp_finite");
        }
    }

    #[test]
    fn non_finite_zone_humidity_fails_closed() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        let mut environment = env(0.60);
        environment.zones[0].humidity_ratio = f64::INFINITY;
        assert_step_fails_closed(&mut eq, &environment, "dehumidifier_zone_rh_finite");
    }

    #[test]
    fn nan_zone_humidity_ratio_fails_closed() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        let mut environment = env(0.60);
        environment.zones[0].humidity_ratio = f64::NAN;
        assert_step_fails_closed(&mut eq, &environment, "dehumidifier_zone_rh_finite");
    }

    #[test]
    fn non_finite_control_step_preserves_humidistat_state() {
        let assert_preserved = |invalid: EnvironmentState| {
            let cfg = config();
            let mut eq = Dehumidifier::new(cfg.clone());
            let environment = env(0.60);
            eq.init(&cfg, &environment).unwrap();
            assert_eq!(eq.update_control(&environment), OperatingMode::Cooling);
            let state_before = eq.save_state().unwrap();

            eq.update_control(&invalid);
            let mut slots = ports();
            assert!(
                matches!(
                    eq.step(&invalid, Duration::from_secs(60), &mut slots),
                    Err(hares_types::HaresError::InvariantViolation { .. })
                ),
                "the non-finite input must fail the step"
            );
            assert_eq!(
                eq.save_state().unwrap(),
                state_before,
                "control must not latch the humidistat off before the failed step"
            );
            assert_eq!(slots.electrical.load_power_w, 0.0);
            assert_eq!(slots.thermal[0].sensible_gain_w, 0.0);
            assert_eq!(slots.humidity[0].moisture_mass_flow_kg_s, 0.0);
        };

        let mut invalid_temperature = env(0.60);
        invalid_temperature.zones[0].temperature_c = f64::NAN;
        assert_preserved(invalid_temperature);
        let mut invalid_humidity = env(0.60);
        invalid_humidity.zones[0].humidity_ratio = f64::NAN;
        assert_preserved(invalid_humidity);
        let mut invalid_voltage = env(0.60);
        invalid_voltage.grid.voltage_pu = f64::NAN;
        assert_preserved(invalid_voltage);
        let mut invalid_humidity_during_outage = env(0.60);
        invalid_humidity_during_outage.zones[0].humidity_ratio = f64::NAN;
        invalid_humidity_during_outage.grid.voltage_pu = 0.0;
        assert_preserved(invalid_humidity_during_outage);
        let mut invalid_pressure = env(0.60);
        invalid_pressure.weather.pressure_kpa = f64::NAN;
        assert_preserved(invalid_pressure);
    }

    #[test]
    fn non_finite_bus_voltage_fails_closed() {
        for voltage_pu in [f64::NAN, f64::INFINITY] {
            let cfg = config();
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.60)).unwrap();
            let mut environment = env(0.60);
            environment.grid.voltage_pu = voltage_pu;
            assert_step_fails_closed(&mut eq, &environment, "dehumidifier_bus_voltage_finite");
        }
    }

    #[test]
    fn non_finite_curve_output_fails_closed() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));
        // The default curve coefficients are compile-time constants, so corrupt
        // one to reach the defensive finiteness branch.
        eq.water_removal_curve.coeffs[0] = f64::NAN;
        assert_step_fails_closed(&mut eq, &env(0.60), "dehumidifier_curve_output_finite");
    }

    #[test]
    fn non_finite_energy_factor_curve_output_fails_closed() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));
        eq.energy_factor_curve.coeffs[0] = f64::INFINITY;
        assert_step_fails_closed(&mut eq, &env(0.60), "dehumidifier_curve_output_finite");
    }

    #[test]
    fn non_finite_curve_failure_preserves_prior_step_and_ports() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.update_control(&env(0.60));
        let mut slots = ports();
        eq.step(&env(0.60), Duration::from_secs(60), &mut slots)
            .unwrap();

        let state_before = eq.save_state().unwrap();
        let telemetry_before = eq.telemetry().clone();
        let core_before = eq.core_output().clone();
        let nominal_before = eq.nominal_electric_draw_w();
        eq.water_removal_curve.coeffs[0] = f64::NAN;

        let mut slots = ports();
        slots.electrical.load_power_w = 17.0;
        slots.electrical.reactive_power_var = 3.0;
        slots.thermal[0].sensible_gain_w = 23.0;
        slots.thermal[0].latent_gain_w = -7.0;
        slots.humidity[0].moisture_mass_flow_kg_s = 0.01;
        let err = eq
            .step(&env(0.60), Duration::from_secs(60), &mut slots)
            .expect_err("a non-finite curve must reject the step");
        assert!(matches!(
            err,
            hares_types::HaresError::InvariantViolation { .. }
        ));
        assert_eq!(slots.electrical.load_power_w, 17.0);
        assert_eq!(slots.electrical.reactive_power_var, 3.0);
        assert_eq!(slots.thermal[0].sensible_gain_w, 23.0);
        assert_eq!(slots.thermal[0].latent_gain_w, -7.0);
        assert_eq!(slots.humidity[0].moisture_mass_flow_kg_s, 0.01);
        assert_eq!(eq.save_state().unwrap(), state_before);
        assert_eq!(eq.telemetry(), &telemetry_before);
        assert_eq!(eq.core_output(), &core_before);
        assert_eq!(eq.nominal_electric_draw_w(), nominal_before);
    }

    #[test]
    fn curve_warning_state_stays_out_of_checkpoint() {
        let cfg = cutoff_config(Some(5.0), None);
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        eq.apply_control(&ControlSignal::ModeOverride {
            mode: OperatingMode::Cooling,
        })
        .unwrap();
        let cold = env_with_temp(14.0, 0.35);
        eq.update_control(&cold);
        let state_before = eq.save_state().unwrap();

        let warning_count = count_curve_cutoff_warnings(|| {
            let mut slots = ports();
            eq.step(&cold, Duration::from_secs(60), &mut slots).unwrap();
        });
        assert_eq!(warning_count, 1);
        assert_eq!(
            eq.save_state().unwrap(),
            state_before,
            "the transient warning latch must not change the checkpoint"
        );
        assert_eq!(
            &state_before[..4],
            &Dehumidifier::checkpoint_version().to_le_bytes()
        );
        assert_eq!(Dehumidifier::checkpoint_version(), 1);
    }

    #[test]
    fn check_part_load_bounds_rejects_non_finite_plf() {
        let cfg = config();
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        let err = eq
            .check_part_load_bounds(f64::NAN, 0.0)
            .expect_err("a NaN PLF must be rejected");
        assert!(matches!(
            err,
            hares_types::HaresError::InvariantViolation { .. }
        ));
        assert!(eq.check_part_load_bounds(1.0, 0.0).is_ok());
    }

    /// The operating bounds are inclusive: exactly 10.0 C and 40.0 C operate,
    /// while 9.9 C and 40.1 C lock out. A `None` bound disables that side.
    #[test]
    fn operating_temperature_bounds_are_inclusive() {
        for (temp_c, expected_on) in [(10.0, true), (40.0, true), (9.9, false), (40.1, false)] {
            let cfg = config();
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.60)).unwrap();
            let mode = eq.update_control(&env_with_temp(temp_c, 0.60));
            assert_eq!(
                mode == OperatingMode::Cooling,
                expected_on,
                "temperature {temp_c} C: expected on={expected_on}, got {mode:?}"
            );
        }

        let cfg = with_operating_limits(&config(), Some(None), Some(None));
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.60)).unwrap();
        assert_eq!(
            eq.update_control(&env_with_temp(9.9, 0.60)),
            OperatingMode::Cooling
        );
        assert_eq!(
            eq.update_control(&env_with_temp(40.1, 0.60)),
            OperatingMode::Cooling
        );
    }

    /// The default PLF curve matches OpenStudio-HPXML's runtime fractions at
    /// PLR = 0.1, 0.5, and 1.0.
    #[test]
    fn default_plf_curve_matches_hpxml_runtime_fractions() {
        let cases: &[(f64, f64, f64)] = &[
            (0.49, 0.1, 0.1 / 0.91),
            (0.50, 0.5, 0.5 / 0.95),
            (0.5125, 1.0, 1.0),
        ];
        for &(zone_rh, expected_plr, expected_rtf) in cases {
            let cfg = config();
            let mut eq = Dehumidifier::new(cfg.clone());
            eq.init(&cfg, &env(0.53)).unwrap();
            eq.update_control(&env(0.53));
            eq.update_control(&env(zone_rh));
            let mut slots = ports();
            eq.step(&env(zone_rh), Duration::from_secs(60), &mut slots)
                .unwrap();

            approx_eq(
                eq.telemetry().get(tk::PART_LOAD_RATIO).unwrap(),
                expected_plr,
            );
            approx_eq(
                eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap(),
                0.90 + 0.10 * expected_plr,
            );
            approx_eq(
                eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap(),
                expected_rtf,
            );
        }
    }

    /// An explicit identity PLF override restores the no-cycling-loss model.
    #[test]
    fn explicit_identity_plf_override_removes_cycling_loss() {
        let mut typed = config()
            .typed::<crate::DehumidifierConfig>()
            .expect("dehumidifier config")
            .clone();
        typed.part_load_curve_coeffs = Some([1.0, 0.0, 0.0, 0.0]);
        let cfg = EquipmentConfig::from_typed(
            "Identity PLF".to_string(),
            "Dehumidifier".to_string(),
            typed,
        )
        .expect("config");
        let mut eq = Dehumidifier::new(cfg.clone());
        eq.init(&cfg, &env(0.53)).unwrap();
        eq.update_control(&env(0.53));
        eq.update_control(&env(0.50));
        let mut slots = ports();
        eq.step(&env(0.50), Duration::from_secs(60), &mut slots)
            .unwrap();

        approx_eq(eq.telemetry().get(tk::PART_LOAD_FACTOR).unwrap(), 1.0);
        approx_eq(eq.telemetry().get(tk::RUNTIME_FRACTION).unwrap(), 0.5);
    }
}
