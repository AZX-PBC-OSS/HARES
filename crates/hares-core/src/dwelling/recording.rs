//! The dwelling's recording layer: the frozen producer bindings and the
//! step's record path.
//!
//! The schema-facing half of the recording (the bindings, the zone column
//! caches and their builders) lives in `hares-output::recording`; this
//! module holds the layer type the dwelling owns: the bindings beside
//! their producer half (the envelope gain columns, whose extractors are
//! typed on the envelope solver's component gains), the report
//! projections, and the step's record path, which writes the row by
//! precomputed index and feeds every report's recorder.
//!
//! The freeze contract: every binding, envelope column and projection
//! resolves against one column index of one schema when the plan is
//! installed. A roster change keeps every report's frozen schema and column
//! selection: the roster-facing bindings re-resolve against the union
//! schema, and a metrics extension may append hidden producer columns
//! (widening the row plan and reclassifying projections against the frozen
//! prefix) without changing any report's published schema. The steady-state
//! step allocates nothing here: the row and the projected-row buffers are
//! the layer's own, reused every step, and every read is by precomputed
//! index.
//!
//! The producers' values enter as borrowed views ([`StepRecordInputs`]);
//! the layer reads no dwelling state beyond them, so the record path is
//! the same writes in the same order whether the dwelling steps once or a
//! fleet steps many.

use std::collections::HashMap;

use hares_envelope::EnvelopeComponentGains;
use hares_equipment::Equipment;
use hares_output::recording::{
    DiagnosticsBindings, EndUseAggregateSlot, OutputRowBindings, ZoneColumnCaches,
};
use hares_output::{
    MetricsCalculator, OutputError, RowPlan, RowWriter, StreamingRecorder, unmet_hvac_load_c,
};
use hares_types::{EndUse, EnvironmentState, HaresError, PortSlots, Unit, ZoneId};

use crate::Actor;

use super::{Result, StepResult};

#[inline]
fn hybrid_battery_electric_w(attribution: hares_equipment::EquipmentPowerAttribution) -> f64 {
    attribution.primary_ac_w + attribution.dc_pv_to_battery_w
}

#[inline]
fn hybrid_pv_electric_w(attribution: hares_equipment::EquipmentPowerAttribution) -> f64 {
    -(attribution.dc_pv_ac_generation_w + attribution.dc_pv_to_battery_w)
}

/// The electric power (W) one equipment books to the `end_use` column this
/// step: the shared hybrid DC-PV/Battery attribution the per-end-use
/// observation channels and the recorder's aggregate columns both read.
///
/// A hybrid battery reports a power attribution: its grid-facing AC flow
/// plus the balanced internal DC transfer books to the battery end use, and
/// the utilized solar negated books to the PV end use, so the two legs
/// cancel in the premise total while the battery round-trip efficiency stays
/// physical. Every other equipment books its net consumption to its own end
/// use and 0.0 to every other column. `end_use` is the queried column.
pub(crate) fn attributed_end_use_electric_w(eq: &dyn Equipment, end_use: &EndUse) -> f64 {
    if let Some(attribution) = eq.power_attribution() {
        if *end_use == EndUse::BATTERY {
            return hybrid_battery_electric_w(attribution);
        }
        if *end_use == EndUse::PV {
            return hybrid_pv_electric_w(attribution);
        }
        return 0.0;
    }
    if eq.declared_end_uses().len() > 1 {
        return eq.electric_power_for_end_use(end_use);
    }
    if eq.descriptor().end_use == *end_use {
        eq.core_output()
            .flows
            .electric_w
            .map_or(0.0, |electric| electric.net_consumption_w())
    } else {
        0.0
    }
}

/// The fuel power (W) one equipment books to the `end_use` column this step:
/// its reported fuel consumption when its declared end use matches, 0.0 for
/// every other column. Fuel has no hybrid split.
pub(crate) fn attributed_end_use_fuel_w(eq: &dyn Equipment, end_use: &EndUse) -> f64 {
    if eq.descriptor().end_use == *end_use {
        eq.core_output()
            .flows
            .fuel_w
            .map_or(0.0, |fuel| fuel.consumption_w)
    } else {
        0.0
    }
}

/// Accumulates one equipment's electric and fuel power (W) into the
/// [`EndUse::STANDARD_END_USES`]-indexed rollup arrays in a single pass,
/// sharing the hybrid DC-PV/Battery attribution with
/// [`attributed_end_use_electric_w`] and [`attributed_end_use_fuel_w`].
pub(crate) fn accumulate_end_use_power(
    eq: &dyn Equipment,
    electric_w: &mut [f64; EndUse::STANDARD_COUNT],
    fuel_w: &mut [f64; EndUse::STANDARD_COUNT],
) {
    let standard_idx = eq.descriptor().end_use.standard_index();
    let flows = &eq.core_output().flows;
    if let Some(attribution) = eq.power_attribution() {
        electric_w[EndUse::BATTERY_STANDARD_INDEX] += hybrid_battery_electric_w(attribution);
        electric_w[EndUse::PV_STANDARD_INDEX] += hybrid_pv_electric_w(attribution);
    } else if eq.declared_end_uses().len() > 1 {
        for declared in eq.declared_end_uses() {
            if let Some(idx) = declared.standard_index() {
                electric_w[idx] += eq.electric_power_for_end_use(declared);
            }
        }
    } else if let Some(idx) = standard_idx
        && let Some(electric) = flows.electric_w
    {
        electric_w[idx] += electric.net_consumption_w();
    }
    if let Some(idx) = standard_idx
        && let Some(fuel) = flows.fuel_w
    {
        fuel_w[idx] += fuel.consumption_w;
    }
}

/// One frozen envelope column: the gain term that produces its value and
/// the slot it writes.
pub(super) type EnvelopeColumn = (fn(&EnvelopeComponentGains) -> f64, Option<usize>);

/// The gain terms the envelope columns read, as (column name, extractor)
/// pairs in a fixed order. Frozen once into the recording layer's
/// envelope columns with each name's resolved slot.
type EnvelopeTerm = (&'static str, fn(&EnvelopeComponentGains) -> f64);

#[cfg_attr(not(feature = "observe"), allow(unused_mut))]
fn envelope_column_terms() -> Vec<EnvelopeTerm> {
    let mut terms: Vec<EnvelopeTerm> = vec![
        // Transmitted (through-glass) flux only, the OCHRE column
        // definition (Envelope.py:1160); the inward-flowing absorbed
        // share is part of `window_solar_w`, not this term.
        ("Window Transmitted Solar Gain (W)", |g| {
            g.window_through_glass_w
        }),
        ("Infiltration Heat Gain - Indoor (W)", |g| g.infiltration_w),
        ("Forced Ventilation Heat Gain - Indoor (W)", |g| {
            g.ventilation_w
        }),
        ("Natural Ventilation Heat Gain - Indoor (W)", |g| {
            g.natural_ventilation_w
        }),
        // Net sensible = direct heat injections on zone air, matching
        // OCHRE's "Net Sensible Heat Gain - {zone} (W)" (zone heat input:
        // occupancy, HVAC, equipment, infiltration, ventilation, window
        // solar). Opaque envelope conduction reaches the zone through the
        // A-matrix surface coupling rather than a direct injection, so it
        // is reported per boundary below instead of here. The gross
        // exterior solar + LWR absorption (`opaque_solar_lwr_w`) is a
        // boundary condition on the exterior RC nodes, not a zone input,
        // and is excluded entirely. Unconditioned duct losses are deposited
        // into the modeled duct zone (the `DuctLoss` category), never into
        // `u[indoor_idx]`, so they are reported by
        // "Duct Loss Heat Gain - Indoor (W)" alone and excluded here. The
        // jacket term is likewise indoor-only, not the all-zone diagnostic.
        ("Net Sensible Heat Gain - Indoor (W)", |g| {
            g.window_solar_w
                + g.infiltration_w
                + g.ventilation_w
                + g.natural_ventilation_w
                + g.internal_gain_w
                + g.indoor_jacket_loss_w
                + g.hvac_heating_w.max(0.0)
                + g.hvac_cooling_w
                + g.residual_ideal_hvac_w
        }),
        ("Internal Heat Gain - Indoor (W)", |g| g.internal_gain_w),
        ("Interior LWR Exchange - Indoor (W)", |g| g.interior_lwr_w),
        // Net conduction from the opaque envelope into the zone (wall +
        // floor + roof interior surfaces) — the inside-face convection
        // term of the zone air heat balance (EnergyPlus ERM 26.1 —
        // "Inside Heat Balance": Interior Convection), aggregated from
        // the three per-boundary terms below. The gross exterior solar +
        // LWR absorption is an outside-face balance driver
        // (EnergyPlus ERM 26.1 — "Outside Surface Heat Balance"): most of
        // it re-leaves via exterior convection and sky exchange, so it is
        // not a load on the conditioned zone.
        ("Opaque Surface Heat Gain - Indoor (W)", |g| {
            g.wall_heat_gain_w + g.floor_heat_gain_w + g.roof_heat_gain_w
        }),
        ("Duct Loss Heat Gain - Indoor (W)", |g| g.duct_loss_w),
        ("Roof Heat Gain - Indoor (W)", |g| g.roof_heat_gain_w),
        ("Floor Heat Gain - Indoor (W)", |g| g.floor_heat_gain_w),
        ("Wall Heat Gain - Indoor (W)", |g| g.wall_heat_gain_w),
        ("Window Heat Gain - Indoor (W)", |g| g.window_heat_gain_w),
        ("Internal Mass Heat Gain - Indoor (W)", |g| {
            g.internal_mass_heat_gain_w
        }),
        ("HVAC Heating Delivered (W)", |g| g.hvac_heating_w),
        ("HVAC Cooling Delivered (W)", |g| g.hvac_cooling_w.abs()),
        // Zone air heat-balance residual from the active discrete operator.
        // Airflow-isolated zones close to machine precision; production zones
        // can retain the documented port-discretization and surface-injection
        // reporting terms.
        ("Zone Air Heat Balance Residual (W)", |g| {
            g.zone_air_balance_residual_w
        }),
    ];
    #[cfg(feature = "observe")]
    terms.extend([
        (
            "Natural Ventilation AFN Flow (m3/s)",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_afn_m3_s)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Single-Sided Floor (m3/s)",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_single_sided_floor_m3_s)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Floor Active (bool)",
            (|g: &EnvelopeComponentGains| {
                if g.natural_ventilation_floor_active {
                    1.0
                } else {
                    0.0
                }
            }) as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Zone Pressure (Pa)",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_zone_pressure_pa)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Mass Residual (kg/s)",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_mass_residual_kg_s)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Iterations (count)",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_iterations)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Scheduled Open Fraction",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_scheduled_open_fraction)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation Effective Open Fraction",
            (|g: &EnvelopeComponentGains| g.natural_ventilation_open_fraction_eff)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation HVAC Interlocked (bool)",
            (|g: &EnvelopeComponentGains| {
                if g.natural_ventilation_hvac_interlocked {
                    1.0
                } else {
                    0.0
                }
            }) as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Natural Ventilation HVAC Delivery Call (bool)",
            (|g: &EnvelopeComponentGains| {
                if g.natural_ventilation_hvac_delivery_call {
                    1.0
                } else {
                    0.0
                }
            }) as fn(&EnvelopeComponentGains) -> f64,
        ),
        (
            "Residual Ideal HVAC Delivered (W)",
            (|g: &EnvelopeComponentGains| g.residual_ideal_hvac_w)
                as fn(&EnvelopeComponentGains) -> f64,
        ),
    ]);
    terms
}

/// Resolves the envelope gain columns of the frozen row plan against the
/// freeze-time column index: the gain terms' names to their producer
/// slots. Runs once per plan build, never per step; the step path calls
/// the frozen extractors and never looks a name up.
pub(super) fn build_envelope_columns(column_index: &HashMap<String, usize>) -> Vec<EnvelopeColumn> {
    envelope_column_terms()
        .into_iter()
        .map(|(name, term)| (term, column_index.get(name).copied()))
        .collect()
}

/// One report's projection of the union row, classified once when the row
/// plan is installed: the identity mapping lets the step push the union row
/// straight to the recorder, every other mapping gathers through the reused
/// scratch buffers. The classification is not per step: it runs only when
/// the plan is installed, so each report's selected columns stay fixed even
/// when a hidden union extension widens the producer row.
#[derive(Debug)]
pub(super) enum ReportProjection {
    /// The report's columns are the union row's slots `0..union_slots` in
    /// order, so the union row is already the report's row.
    Identity,
    /// The union slots the report's columns select, in the report's own
    /// column order. When a hybrid joins after the reports froze and its
    /// balancing aggregate is absent from a report, the projected cell must
    /// remove the hidden leg so the report keeps its frozen producer
    /// semantics: `hybrid_adjustment` identifies that cell and which side of
    /// the balanced PV/Battery transfer it restores.
    Gather {
        slots: Vec<usize>,
        hybrid_adjustment: Option<HybridProjectionAdjustment>,
    },
}

/// The projected cell a pre-hybrid frozen report adjusts to remove a hidden
/// hybrid leg. `Battery` carries the report's Battery cell, which must drop
/// the hidden PV transfer to keep the net-battery fallback; `Pv` carries the
/// report's PV cell, which must drop the hidden Battery-led PV leg to keep
/// standalone PV values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HybridProjectionAdjustment {
    Battery(usize),
    Pv(usize),
}

impl HybridProjectionAdjustment {
    #[inline]
    fn apply(self, row: &mut [f64], hybrid_pv_adjustment_kw: f64) {
        match self {
            Self::Battery(position) => row[position] -= hybrid_pv_adjustment_kw,
            Self::Pv(position) => row[position] += hybrid_pv_adjustment_kw,
        }
    }
}

impl ReportProjection {
    /// Classifies one report's projection against the union row's width.
    /// `hybrid_slots` carries the premise-total, Battery and PV producer
    /// slots when the roster has a fully bound hybrid.
    /// `hybrid_at_report_freeze` distinguishes a fresh hybrid's balanced
    /// producer semantics from a pre-hybrid report's frozen fallback. In the
    /// latter case the visible cell needs repair whenever its balancing
    /// aggregate is absent from that report, whether the hidden counterpart
    /// existed at freeze or was appended by a later metrics extension.
    fn classify(
        projection: &[usize],
        union_slots: usize,
        hybrid_slots: Option<(usize, usize, usize)>,
        hybrid_at_report_freeze: bool,
    ) -> Self {
        if projection.len() == union_slots && projection.iter().copied().eq(0..union_slots) {
            Self::Identity
        } else {
            let hybrid_adjustment = hybrid_slots.and_then(|(total, battery, pv)| {
                if hybrid_at_report_freeze {
                    return None;
                }
                if projection.contains(&battery) && !projection.contains(&pv) {
                    projection
                        .iter()
                        .position(|&slot| slot == battery)
                        .map(HybridProjectionAdjustment::Battery)
                } else if projection.contains(&pv)
                    && !projection.contains(&battery)
                    && projection.contains(&total)
                {
                    projection
                        .iter()
                        .position(|&slot| slot == pv)
                        .map(HybridProjectionAdjustment::Pv)
                } else {
                    None
                }
            });
            Self::Gather {
                slots: projection.to_vec(),
                hybrid_adjustment,
            }
        }
    }
}

/// The dwelling's recording layer: the frozen producer bindings and the
/// step's record path's own state. Installed by every roster change's
/// plan (the bindings follow the roster, the rest the schema freeze).
#[derive(Default)]
pub(super) struct RecordingLayer {
    /// The row plan's producer bindings, resolved at freeze: the
    /// dwelling-level columns, the per-equipment columns, the end-use
    /// aggregates and the actor columns.
    pub(super) bindings: OutputRowBindings,
    /// The envelope gain columns, frozen beside the bindings against the
    /// same column index: the gain term that feeds each slot.
    pub(super) envelope_columns: Vec<EnvelopeColumn>,
    /// The pre-resolved zone column caches: the record path's writes
    /// (temperature, infiltration, interior LWR, per-zone HVAC
    /// attribution) go through them, and the state-snapshot phase's
    /// zone-temperature fill reads the environment indices.
    pub(super) zones: ZoneColumnCaches,
    /// The row plan's per-report projections, classified at plan install:
    /// an identity report pushes the union row itself, a gather report its
    /// selected slots (plus any frozen-visibility hybrid repair). The layer
    /// pushes each report's row to its recorder through these.
    pub(super) projections: Vec<ReportProjection>,
    /// Reused scratch for the per-report projected rows: the union row's
    /// values one report's projection selects, pushed to that report's
    /// recorder. Cleared and refilled per report per step.
    projected_row_buf: Vec<f64>,
    /// The projected row's validity, parallel to `projected_row_buf`, fed
    /// to the recorders with every pushed row.
    projected_valid_buf: Vec<bool>,
}

/// The step's producer values, borrowed for one record call: everything
/// the record path reads of the dwelling, nothing more. Every field is a
/// borrow or a copy, so the steady-state record allocates nothing.
pub(super) struct StepRecordInputs<'a> {
    /// The step's own observable output (the timestamp, the net electric
    /// power, the HVAC delivery and gas totals the dwelling-level columns
    /// read).
    pub(super) step: &'a StepResult,
    /// The step's environment state: the weather channels and the current
    /// time the environment columns read.
    pub(super) env: &'a EnvironmentState,
    /// The port slots, still holding the step's equipment contributions
    /// (`ports.zero()` runs after the record): the fuel and thermal
    /// attribution columns read them.
    pub(super) ports: &'a PortSlots,
    /// The step's number, the diagnostics row's `step` column.
    pub(super) step_number: u64,
    /// The thermostat setpoint deadband (C) the run resolved: the config's
    /// value when given, else the shared default. The unmet-load band
    /// widens each active bound by half this value.
    pub(super) setpoint_deadband_c: f64,
    /// The solver's net reactive power, the `Total Reactive Power (kVAR)`
    /// column's value.
    pub(super) net_reactive_var: f64,
    /// The step's zone temperatures, in the roster's zone order (the
    /// reused scratch the state-snapshot phase filled).
    pub(super) zone_temps: &'a [(ZoneId, f64)],
    /// Per equipment, index-aligned with `equipment`: whether its step
    /// failed and was rolled back (the flow columns record no flow).
    pub(super) step_failed: &'a [bool],
    /// The equipment roster, in vector order: the core outputs and the
    /// telemetry the per-equipment columns read.
    pub(super) equipment: &'a [Box<dyn Equipment>],
    /// The actor roster, in registration order: the telemetry the actor
    /// columns read.
    pub(super) actors: &'a [Box<dyn Actor>],
    /// The envelope solver's component gains for the step: the envelope
    /// gain columns' and the diagnostics block's producer values.
    pub(super) gains: &'a EnvelopeComponentGains,
    /// The electrical solver, holding the step's per-bus solved state (the
    /// net active/reactive power and the switchover-unserved energy the
    /// per-bus columns read after the port accumulators are cleared).
    pub(super) electrical: &'a hares_envelope::ElectricalSolver,
    /// The step's per-island-component imbalance, in the topology's canonical
    /// component order: the per-component columns' producer values.
    pub(super) island_components: &'a [(f64, f64)],
}

/// The actor telemetry views the bindings' build reads: each actor's
/// name and telemetry, in actor order. The `Actor` trait is the
/// dwelling's; the bindings' builder reads exactly this slice of it.
pub(super) fn actor_telemetry_views<'a>(
    actors: &[&'a dyn Actor],
) -> Vec<(&'a str, Option<&'a hares_types::Telemetry>)> {
    actors.iter().map(|a| (a.name(), a.telemetry())).collect()
}

impl RecordingLayer {
    /// Installs the frozen row plan's per-report projections, classifying
    /// each once here (at plan install) into the identity fast path or a
    /// gather. The bindings and the plan are frozen together, so a plan
    /// install is the only place a projection can change.
    pub(super) fn install_projections(&mut self, plan: &RowPlan, hybrid_at_report_freeze: bool) {
        let union_slots = plan.slots();
        let hybrid_slots = match (
            self.bindings.dwelling.total_electric,
            self.bindings.hybrid_battery_end_use_slot,
            self.bindings.pv_end_use_slot,
        ) {
            (Some(total), Some(battery), Some(pv)) => Some((total, battery, pv)),
            _ => None,
        };
        self.projections = plan
            .projections()
            .iter()
            .map(|projection| {
                ReportProjection::classify(
                    projection,
                    union_slots,
                    hybrid_slots,
                    hybrid_at_report_freeze,
                )
            })
            .collect();
        // Reserve the gather scratch for the widest projected row here, at
        // plan install, so the first step after an install (including a
        // frozen union extension that turns an identity report into a
        // gather of the frozen prefix) allocates nothing.
        let widest = self
            .projections
            .iter()
            .map(|projection| match projection {
                ReportProjection::Identity => 0,
                ReportProjection::Gather { slots, .. } => slots.len(),
            })
            .max()
            .unwrap_or(0);
        if self.projected_row_buf.capacity() < widest {
            self.projected_row_buf
                .reserve(widest - self.projected_row_buf.len());
        }
        if self.projected_valid_buf.capacity() < widest {
            self.projected_valid_buf
                .reserve(widest - self.projected_valid_buf.len());
        }
    }

    /// Writes one step's row and feeds every report's recorder: the
    /// dwelling-level columns, the per-equipment columns, the end-use
    /// aggregates, the actor telemetry columns, the zone columns, the
    /// envelope gain columns and the diagnostics block, then the run
    /// metrics' accumulation and the per-report projected pushes.
    ///
    /// Every write is by precomputed index; the write order is the
    /// producer order the row plan froze. A callback error ends the run
    /// the way the failure budget does (the caller latches it); every
    /// other recorder failure is an I/O error.
    pub(super) fn record_step(
        &mut self,
        writer: &mut RowWriter<'_>,
        inputs: &StepRecordInputs<'_>,
        metrics: Option<&mut MetricsCalculator>,
        recorders: &mut [StreamingRecorder],
    ) -> Result<()> {
        // The row's Time: the step's naive local wall clock, written once
        // per row as the milliseconds the Timestamp(Millisecond, None)
        // field carries.
        let time_ms = inputs.step.timestamp.and_utc().timestamp_millis();
        let dwelling_columns = &mut self.bindings.dwelling;

        if let Some(idx) = dwelling_columns.total_electric {
            writer.write(idx, inputs.step.net_electric_power_w);
        }
        if let Some(idx) = dwelling_columns.total_gas {
            // The value is W (SI); the column's declared therms/hour unit
            // converts once in the writer.
            writer.write(idx, inputs.step.gas_power_w);
        }
        if let Some(idx) = dwelling_columns.total_reactive {
            writer.write(idx, inputs.net_reactive_var);
        }

        // Per-equipment columns via the frozen plan's producer bindings. The
        // state columns (mode, setpoint, SOC, schedule) read the committed
        // state; the flow and telemetry columns read what the equipment
        // delivered this step, which for a failed-and-rolled-back step is
        // nothing. The telemetry-backed columns read through their cached
        // slot, so a key is hashed once per schema generation, never per
        // step.
        for (eq_idx, (eq, cols)) in inputs
            .equipment
            .iter()
            .zip(self.bindings.equipment.iter_mut())
            .enumerate()
        {
            let co = eq.core_output();
            if let Some(idx) = cols.mode {
                writer.write_opt(idx, co.state.operating_mode.map(|m| m.as_code()));
            }
            if let Some(idx) = cols.setpoint {
                writer.write_opt(idx, co.state.setpoint_c);
            }
            if let Some(idx) = cols.soc {
                writer.write_opt(idx, co.state.soc.map(|soc| soc.get()));
            }
            if let Some(idx) = cols.schedule {
                let is_active = co
                    .state
                    .operating_mode
                    .is_some_and(|m| m != hares_types::OperatingMode::Off);
                writer.write(idx, if is_active { 1.0 } else { 0.0 });
            }
            if let Some(idx) = cols.speed {
                writer.write_opt(idx, co.state.speed_index.map(f64::from));
            }
            if let Some(col) = &mut cols.defrost_state {
                writer.write_opt(col.column, col.get(eq.telemetry())); // allowed: defrost cycle state remains telemetry-only until CoreOutput gains a defrost_state field.
            }
            for col in &mut cols.state_telemetry_columns {
                writer.write_opt(col.column, col.get(eq.telemetry())); // allowed: telemetry pass-through binds pre-resolved keys in TelemetryColumn.key.
            }
            if inputs.step_failed[eq_idx] {
                // The step failed and was rolled back: the equipment
                // delivered nothing this step. The not-nullable flow
                // columns read their inactive zeros (the same zeros the
                // success path's substitutions give an inactive
                // component), and the nullable ones stay unwritten, null.
                if let Some(idx) = cols.electric_power {
                    writer.write(idx, 0.0);
                }
                if let Some(idx) = cols.gas_power {
                    writer.write(idx, 0.0);
                }
                if let Some(idx) = cols.capacity {
                    writer.write(idx, 0.0);
                }
                if let Some(idx) = cols.reactive_power {
                    writer.write(idx, 0.0);
                }
                if let Some(idx) = cols.energy_kwh {
                    writer.write(idx, 0.0);
                }
                if let Some(col) = &cols.er_power {
                    writer.write(col.column, 0.0);
                }
                if let Some(col) = &cols.fan_power {
                    writer.write(col.column, 0.0);
                }
                if let Some(idx) = cols.main_power {
                    writer.write(idx, 0.0);
                }
                if let Some(col) = &cols.runtime_fraction {
                    writer.write(col.column, 0.0);
                }
                if let Some(col) = &cols.latent_gains {
                    writer.write(col.column, 0.0);
                }
                continue;
            }
            if let Some(idx) = cols.electric_power {
                // Not nullable: the quantity is physically zero when its
                // component is inactive (an undeclared channel is the zero,
                // the declared one's absence the contract's wiring defect).
                writer.write(
                    idx,
                    co.flows.electric_w.map_or(0.0, |e| e.net_consumption_w()),
                );
            }
            if let Some(idx) = cols.gas_power {
                writer.write(idx, co.flows.fuel_w.map_or(0.0, |f| f.consumption_w));
            }
            if let Some(idx) = cols.capacity {
                // Capacity column is always a positive magnitude (OCHRE HVAC.py:598:
                // `capacity_list` is asserted strictly positive). thermal_output_w uses
                // the signed convention (negative for cooling), so take abs().
                // Not nullable: 0.0 when the equipment reports no thermal
                // channel (inactive).
                let capacity_w = co
                    .flows
                    .thermal_output_w
                    .map(f64::abs)
                    .or(co.flows.sensible_cooling_w.map(f64::abs))
                    .unwrap_or(0.0);
                writer.write(idx, capacity_w);
            }
            if let Some(idx) = cols.cop {
                // Nullable: the COP of a step with no compressor input is
                // undefined, the cell null (today a 0.0 sentinel).
                writer.write_opt(idx, co.performance.cop);
            }
            if let Some(idx) = cols.reactive_power {
                let q = co.flows.reactive_power_var.unwrap_or(0.0);
                writer.write(idx, q);
                if let Some(pf_idx) = cols.power_factor {
                    let p = co.flows.electric_w.map_or(0.0, |e| e.signed_w());
                    let s = (p * p + q * q).sqrt();
                    // Zero apparent power has no power factor: the ratio is
                    // undefined, the cell null (today it carried the 1.0
                    // sentinel).
                    writer.write_opt(pf_idx, (s > 1e-9).then(|| (p / s).abs()));
                }
            }
            if let Some(idx) = cols.energy_kwh {
                let dt_s = inputs.env.time_step_secs();
                // Not nullable: the step's energy is zero when the
                // equipment drew nothing. The value is the step's J (SI);
                // the column's declared kWh unit converts once in the
                // writer.
                writer.write(
                    idx,
                    co.flows.electric_w.map_or(0.0, |e| e.net_consumption_w()) * dt_s,
                );
            }
            if let Some(col) = &mut cols.er_power {
                // OCHRE HVAC.py:1464-1467: ER Power = er_capacity * er_eir_rated * space_fraction / 1000.
                // Maps to BACKUP_ER_KW (already space-fraction-adjusted in heater step).
                writer.write(
                    col.column,
                    col.get(eq.telemetry()).unwrap_or(0.0), // allowed: ER power remains telemetry-only until CoreOutput gains an er_power field.
                );
            }
            // Per-equipment HVAC performance columns at v7.
            // Some read from CoreOutput (setpoint, capacity, COP, speed, main_power),
            // the rest remain telemetry-only until their fields are promoted.
            if let Some(col) = &mut cols.shr {
                // The sensible heat ratio exists while the step delivered
                // sensible cooling: the cell is null otherwise (the
                // telemetry key holds the last cooling step's value, not a
                // per-step presence), never a 0.0 sentinel. The read is
                // gated before the cached lookup so a non-cooling step
                // never reads the last cooling step's value.
                let value = co
                    .flows
                    .sensible_cooling_w
                    .filter(|sc| *sc < 0.0)
                    .and_then(|_| col.get(eq.telemetry())); // allowed: SHR remains telemetry-only until CoreOutput gains an SHR field.
                writer.write_opt(col.column, value);
            }
            if let Some(col) = &mut cols.fan_power {
                writer.write(
                    col.column,
                    col.get(eq.telemetry()).unwrap_or(0.0), // allowed: fan power remains telemetry-only until CoreOutput gains a fan power field.
                );
            }
            if let Some(idx) = cols.main_power {
                writer.write(idx, co.performance.main_power_w.unwrap_or(0.0));
            }
            if let Some(col) = &mut cols.runtime_fraction {
                writer.write(
                    col.column,
                    col.get(eq.telemetry()).unwrap_or(0.0), // allowed: runtime fraction remains telemetry-only until CoreOutput gains an RTF field.
                );
            }
            if let Some(col) = &mut cols.latent_gains {
                // OCHRE HVAC.py:595: Latent Gains = latent_gain * space_fraction (pre-DSE).
                writer.write(
                    col.column,
                    col.get(eq.telemetry()).unwrap_or(0.0), // allowed: latent gains remains telemetry-only until CoreOutput gains a latent gains field.
                );
            }
            if let Some(col) = &mut cols.duct_losses {
                // Aggregate column: sum duct_loss_w across all HVAC equipment.
                // All HVAC contributions are accumulated into the same row slot.
                writer.add(
                    col.column,
                    col.get(eq.telemetry()).unwrap_or(0.0), // allowed: duct loss remains telemetry-only until CoreOutput gains a duct loss field.
                );
            }
            for col in &mut cols.flow_telemetry_columns {
                writer.write_opt(col.column, col.get(eq.telemetry())); // allowed: telemetry pass-through binds pre-resolved keys in TelemetryColumn.key.
            }
        }

        // The slots whose value is the row's zero every step: the summed
        // cells' accumulator when its contributors exist, and the
        // not-nullable columns a roster change orphaned (see the
        // bindings' builder).
        for &slot in &self.bindings.always_valid_slots {
            writer.mark_valid(slot);
        }

        // Per-EndUse aggregate electric power columns.
        // Each equipment's electric power is accumulated into the aggregate column
        // for its EndUse category (e.g. all HVAC_HEATING equipment contribute to
        // "HVAC Heating End Use Electric Power (kW)").
        for (eq_idx, &aggregate_slot) in self
            .bindings
            .end_use_aggregates
            .iter()
            .take(inputs.equipment.len())
            .enumerate()
        {
            if inputs.step_failed[eq_idx] {
                continue;
            }
            let eq = &inputs.equipment[eq_idx];
            match aggregate_slot {
                EndUseAggregateSlot::DualHvac { heating, cooling } => {
                    // A dual-mode HVAC unit splits its meter across the heating
                    // and cooling aggregates with the equipment's own exact
                    // channel split; the two channels sum to the meter.
                    if let Some(idx) = heating {
                        writer.add(idx, eq.electric_power_for_end_use(&EndUse::HVAC_HEATING));
                    }
                    if let Some(idx) = cooling {
                        writer.add(idx, eq.electric_power_for_end_use(&EndUse::HVAC_COOLING));
                    }
                }
                EndUseAggregateSlot::Single(agg_idx_opt) => {
                    // A hybrid battery books the balanced internal DC-PV transfer:
                    // its Battery column carries the grid-facing flow plus the solar
                    // charging, and the shared PV column carries the utilized solar
                    // negated. The two cancel in the premise total, and the battery
                    // round-trip efficiency stays physical without `metrics.rs`
                    // knowing the hybrid exists. When a hybrid joins after recording
                    // began and the frozen schema lacks one aggregate, the `else if`
                    // branch falls back to booking net consumption to Battery (if
                    // Battery exists but PV does not); if a full row has standalone
                    // PV and a premise total but no Battery aggregate, both branches
                    // are skipped so no unbalanced negative PV leg is written. When
                    // metrics already carry the counterpart in the hidden union (or
                    // append it), the balanced write lands in both slots and
                    // `ReportProjection` restores the pre-hybrid frozen report's
                    // visible cell. A PV-only projection has no premise total to
                    // balance and keeps the hybrid's utilized solar directly.
                    if eq.power_attribution().is_some()
                        && let Some(pv_idx) = self.bindings.pv_end_use_slot
                        && (agg_idx_opt.is_some() || dwelling_columns.total_electric.is_none())
                    {
                        if let Some(idx) = agg_idx_opt {
                            writer.add(
                                idx,
                                attributed_end_use_electric_w(
                                    eq.as_ref(),
                                    &eq.descriptor().end_use,
                                ),
                            );
                        }
                        writer.add(
                            pv_idx,
                            attributed_end_use_electric_w(eq.as_ref(), &EndUse::PV),
                        );
                    } else if let Some(idx) = agg_idx_opt {
                        writer.add(
                            idx,
                            eq.core_output()
                                .flows
                                .electric_w
                                .map_or(0.0, |e| e.net_consumption_w()),
                        );
                    }
                }
            }
        }

        // Actor telemetry columns: pre-resolved bindings avoid per-timestep
        // format!() allocation and key hashing (parallel to the plan's
        // equipment bindings). A key the actor did not emit this step
        // leaves its cell unwritten, null.
        for (actor, pre_resolved) in inputs.actors.iter().zip(&mut self.bindings.actors) {
            if let Some(tel) = actor.telemetry() {
                for col in pre_resolved {
                    if let Some(value) = col.get(tel) {
                        // The actors hold SI values; the declared unit's
                        // reporting column converts once in the writer.
                        writer.write(col.column, value);
                    }
                }
            }
        }

        // Zone temperature columns -- direct index lookup, no allocations.
        for (i, &(_, temp_c)) in inputs.zone_temps.iter().enumerate() {
            if let Some(idx) = self.zones.zone_temp_col_indices[i] {
                writer.write(idx, temp_c);
            }
        }
        if self.zones.is_multi_zone
            && let Some(idx) = self.zones.indoor_temperature_column
        {
            let mut weighted = 0.0;
            let mut total_area = 0.0;
            for (i, &(_, temp_c)) in inputs.zone_temps.iter().enumerate() {
                let area = self.zones.zone_floor_areas.get(i).copied().unwrap_or(0.0);
                if area > 0.0 {
                    weighted += temp_c * area;
                    total_area += area;
                }
            }
            if total_area > 0.0 {
                writer.write(idx, weighted / total_area);
            }
        }
        // Fallback for old-style column name
        if let Some(idx) = dwelling_columns.indoor_temp_fallback
            && let Some(&(_, temp_c)) = inputs.zone_temps.first()
        {
            writer.write(idx, temp_c);
        }
        if self.zones.is_multi_zone {
            let pressure_pa = inputs.env.weather.pressure_pa();
            for zone in &inputs.env.zones {
                if let Some(idx) = self.zones.humidity_column(zone.id) {
                    writer.write(idx, zone.humidity_ratio);
                }
                if let Some(idx) = self.zones.relative_humidity_column(zone.id) {
                    let rh = hares_physics::psychrometrics::relative_humidity(
                        zone.temperature_c,
                        zone.humidity_ratio,
                        pressure_pa,
                    );
                    writer.write(idx, rh * 100.0);
                }
            }
            // Per-zone setpoint chains: each zone reads its own serving
            // equipment's thermostat state, not only the first HVAC unit.
            for (zone_id, cols) in &self.zones.setpoint_columns {
                let mut heating_state = None;
                let mut cooling_state = None;
                for eq in inputs.equipment {
                    if eq.descriptor().zone != Some(*zone_id) {
                        continue;
                    }
                    let Some(state) = eq.thermostat_setpoint_state() else {
                        continue;
                    };
                    if heating_state.is_none()
                        && (state.scheduled_heating_c.is_some()
                            || state.runtime_heating_c.is_some())
                    {
                        heating_state = Some(state);
                    }
                    if cooling_state.is_none()
                        && (state.scheduled_cooling_c.is_some()
                            || state.runtime_cooling_c.is_some())
                    {
                        cooling_state = Some(state);
                    }
                }
                if let Some(state) = heating_state {
                    if let Some(idx) = cols.scheduled_heating {
                        writer.write_opt(idx, state.scheduled_heating_c);
                    }
                    if let Some(idx) = cols.runtime_heating {
                        writer.write_opt(idx, state.runtime_heating_c);
                    }
                } else if let Some(setpoint_c) = cols.fixed_heating_c
                    && let Some(idx) = cols.scheduled_heating
                {
                    writer.write_opt(idx, Some(setpoint_c));
                }
                if let Some(state) = cooling_state {
                    if let Some(idx) = cols.scheduled_cooling {
                        writer.write_opt(idx, state.scheduled_cooling_c);
                    }
                    if let Some(idx) = cols.runtime_cooling {
                        writer.write_opt(idx, state.runtime_cooling_c);
                    }
                } else if let Some(setpoint_c) = cols.fixed_cooling_c
                    && let Some(idx) = cols.scheduled_cooling
                {
                    writer.write_opt(idx, Some(setpoint_c));
                }
            }
            // Per-zone envelope gain columns from the solver's per-zone
            // records.
            for (zone_id, cols) in &self.zones.envelope_columns {
                let Some((_, gains)) = inputs
                    .gains
                    .by_zone
                    .iter()
                    .find(|(candidate, _)| candidate == zone_id)
                else {
                    continue;
                };
                if let Some(idx) = cols.window_solar {
                    writer.write(idx, gains.window_solar_w);
                }
                if let Some(idx) = cols.wall_heat_gain {
                    writer.write(idx, gains.wall_heat_gain_w);
                }
                if let Some(idx) = cols.floor_heat_gain {
                    writer.write(idx, gains.floor_heat_gain_w);
                }
                if let Some(idx) = cols.roof_heat_gain {
                    writer.write(idx, gains.roof_heat_gain_w);
                }
                if let Some(idx) = cols.window_heat_gain {
                    writer.write(idx, gains.window_heat_gain_w);
                }
                if let Some(idx) = cols.internal_mass_heat_gain {
                    writer.write(idx, gains.internal_mass_heat_gain_w);
                }
                if let Some(idx) = cols.interzone_partition_heat_gain {
                    writer.write(idx, gains.interzone_partition_heat_gain_w);
                }
                if let Some(idx) = cols.interzone_sensible_heat_gain {
                    writer.write(idx, gains.interzone_heat_gain_w);
                }
                if let Some(idx) = cols.internal_gain {
                    writer.write(idx, gains.internal_gain_w);
                }
                if let Some(idx) = cols.ventilation {
                    writer.write(idx, gains.ventilation_w);
                }
                if let Some(idx) = cols.natural_ventilation {
                    writer.write(idx, gains.natural_ventilation_w);
                }
                if let Some(idx) = cols.zone_air_balance_residual {
                    writer.write(idx, gains.zone_air_balance_residual_w);
                }
            }
            // Per-connection doorway flows from the step's domain updates.
            let thermal_update = inputs.env.domains.thermal.get();
            let humidity_update = inputs.env.domains.humidity.get();
            for doorway in &self.zones.doorway_columns {
                let thermal = thermal_update.and_then(|update| {
                    update
                        .interzone_exchanges
                        .iter()
                        .find(|exchange| exchange.connection_id == doorway.connection_id)
                });
                if let Some(exchange) = thermal {
                    if let Some(idx) = doorway.volume_flow {
                        writer.write(idx, exchange.volume_flow_m3_s);
                    }
                    if let Some(idx) = doorway.mass_flow {
                        writer.write(idx, exchange.mass_flow_kg_s);
                    }
                    if let Some(idx) = doorway.sensible_w {
                        writer.write(idx, exchange.sensible_w);
                    }
                }
                if let Some(idx) = doorway.moisture_flow {
                    let moisture = humidity_update
                        .and_then(|update| {
                            update
                                .interzone_exchanges
                                .iter()
                                .find(|exchange| exchange.connection_id == doorway.connection_id)
                        })
                        .and_then(|exchange| exchange.moisture_mass_flow_kg_s);
                    writer.write_opt(idx, moisture);
                }
            }
        }

        if let Some(idx) = dwelling_columns.outdoor_dry_bulb {
            writer.write(idx, inputs.env.weather.outdoor_temp_c);
        }

        // Envelope, boundary, and HVAC thermal gains, written through the
        // plan's frozen gain terms and column indices.
        let gains = inputs.gains;
        for &(term, idx) in &self.envelope_columns {
            if let Some(idx) = idx {
                writer.write(idx, term(gains));
            }
        }

        if let Some(idx) = dwelling_columns.ground_temp {
            writer.write(idx, inputs.env.weather.ground_temp_c);
        }
        if let Some(idx) = dwelling_columns.mains_temp {
            writer.write(idx, inputs.env.weather.mains_temp_c);
        }
        // The engine's per-step weather channels (the resample_weather
        // row): the run's internal series, the values the environment's
        // evaluation carried this step.
        if let Some(idx) = dwelling_columns.outdoor_humidity_ratio {
            writer.write(idx, inputs.env.weather.outdoor_humidity_ratio);
        }
        if let Some(idx) = dwelling_columns.pressure_kpa {
            writer.write(idx, inputs.env.weather.pressure_kpa);
        }
        if let Some(idx) = dwelling_columns.wind_speed_m_s {
            writer.write(idx, inputs.env.weather.wind_speed_m_s);
        }
        if let Some(idx) = dwelling_columns.sky_temp_c {
            writer.write(idx, inputs.env.weather.sky_temp_c);
        }
        if let Some(idx) = dwelling_columns.ghi_w_m2 {
            writer.write(idx, inputs.env.weather.ghi_w_m2);
        }
        if let Some(idx) = dwelling_columns.dni_w_m2 {
            writer.write(idx, inputs.env.weather.dni_w_m2);
        }
        if let Some(idx) = dwelling_columns.dhi_w_m2 {
            writer.write(idx, inputs.env.weather.dhi_w_m2);
        }
        if let Some(idx) = dwelling_columns.grid_frequency_hz {
            writer.write(idx, inputs.env.grid.frequency_hz);
        }

        // Conditional per-bus electrical columns: the solver's per-bus
        // solved state, the bus voltage and energization, and the
        // switchover-unserved energy. No slots are bound on a legacy
        // single-bus schema.
        for bus_cols in &self.bindings.buses {
            let bus = bus_cols.bus_id;
            if let Some(idx) = bus_cols.net_active_w {
                writer.write(idx, inputs.electrical.bus_net_active_w(bus));
            }
            if let Some(idx) = bus_cols.net_reactive_var {
                writer.write(idx, inputs.electrical.bus_net_reactive_var(bus));
            }
            if let Some(idx) = bus_cols.voltage_pu {
                writer.write(idx, inputs.env.grid.bus_voltage_pu(bus));
            }
            if let Some(idx) = bus_cols.energized {
                writer.write(
                    idx,
                    if inputs.env.grid.bus_energized(bus) {
                        1.0
                    } else {
                        0.0
                    },
                );
            }
            if let Some(idx) = bus_cols.switchover_unserved_energy_j {
                writer.write(idx, inputs.electrical.bus_switchover_unserved_energy_j(bus));
            }
        }

        // Conditional per-island-component imbalance columns, in canonical
        // component order. A component with no retained entry records zero,
        // so a utility-up step reports no island imbalance.
        for (component, cols) in self.bindings.island_components.iter().enumerate() {
            let (unserved_w, excess_w) = inputs
                .island_components
                .get(component)
                .copied()
                .unwrap_or((0.0, 0.0));
            if let Some(idx) = cols.unserved_w {
                writer.write(idx, unserved_w);
            }
            if let Some(idx) = cols.excess_w {
                writer.write(idx, excess_w);
            }
        }

        // Dwelling-level setpoint chains: the axis-specific HVAC unit's
        // typed setpoint state, read once per axis per step. Each axis binds
        // the first roster unit whose thermostat serves it, so a split
        // furnace and AC home reads heating from the furnace and cooling
        // from the AC, while a dual-axis unit serves both. On a multi-zone
        // report both sources are unbound and these legacy cells stay null;
        // the per-zone setpoint columns are the multi-zone surface. A unit
        // removed mid-run re-resolves the bindings with the roster, and a
        // roster with no unit for an axis leaves that chain's cells null. The
        // inactive runtime tier stays unwritten (null); a valid `0.0 C`
        // override writes valid `0.0`, and a disabled schedule writes its
        // `-999.0`/`+999.0` sentinel verbatim.
        let heating_state = dwelling_columns
            .heating_setpoint_source
            .and_then(|source| inputs.equipment.get(source))
            .and_then(|eq| eq.thermostat_setpoint_state());
        let cooling_state = dwelling_columns
            .cooling_setpoint_source
            .and_then(|source| inputs.equipment.get(source))
            .and_then(|eq| eq.thermostat_setpoint_state());
        if let Some(state) = heating_state {
            if let Some(idx) = dwelling_columns.scheduled_heating_setpoint {
                writer.write_opt(idx, state.scheduled_heating_c);
            }
            if let Some(idx) = dwelling_columns.runtime_heating_setpoint {
                writer.write_opt(idx, state.runtime_heating_c);
            }
        }
        if let Some(state) = cooling_state {
            if let Some(idx) = dwelling_columns.scheduled_cooling_setpoint {
                writer.write_opt(idx, state.scheduled_cooling_c);
            }
            if let Some(idx) = dwelling_columns.runtime_cooling_setpoint {
                writer.write_opt(idx, state.runtime_cooling_c);
            }
        }

        // The signed unmet HVAC load: the indoor temperature against the
        // active band, from the shared evaluator. The indoor temperature
        // is the roster's own indoor zone (never a ground or attic
        // temperature); a step with no indoor zone, no active bound (a
        // free-floating home or every axis disabled), a non-finite input, or
        // a multi-zone report (both legacy setpoint sources unbound) leaves
        // the cell null.
        if let Some(idx) = dwelling_columns.unmet_hvac_load
            && let Some(indoor_temp_c) = self
                .zones
                .indoor_zone_index
                .and_then(|i| inputs.zone_temps.get(i))
                .map(|&(_, temp_c)| temp_c)
            && let Some(value) = unmet_hvac_load_c(
                indoor_temp_c,
                inputs.setpoint_deadband_c,
                heating_state.and_then(|state| state.effective_heating_c()),
                cooling_state.and_then(|state| state.effective_cooling_c()),
            )
        {
            writer.write(idx, value);
        }

        for &(zone, value) in &gains.infiltration_by_zone {
            if let Some(idx) = self.zones.infiltration_column(zone) {
                writer.write(idx, value);
            }
        }

        for &(zone, value) in &gains.interior_lwr_by_zone {
            if let Some(idx) = self.zones.interior_lwr_column(zone) {
                writer.write(idx, value);
            }
        }

        // Per-zone HVAC thermal attribution: read sensible gains by category
        // from the thermal port accumulators. Ports still hold equipment-step
        // values because ports.zero() runs AFTER record_step.
        // The basement zone receives HvacHeating/HvacCooling directly
        // (not merged into conditioned); duct zones are tagged DuctLoss which
        // is reported in the separate "HVAC Duct Losses (W)" column at
        // verbosity 5, not here.
        for thermal in &inputs.ports.thermal {
            if let Some((heat_idx, cool_idx)) = self.zones.hvac_thermal_columns(thermal.zone) {
                writer.write(
                    heat_idx,
                    thermal.sensible_for_category(hares_types::ThermalCategory::HvacHeating),
                );
                writer.write(
                    cool_idx,
                    thermal
                        .sensible_for_category(hares_types::ThermalCategory::HvacCooling)
                        .abs(),
                );
            }
        }

        // Per-zone multi-head HVAC telemetry columns: sum the dual-mode
        // equipment's per-zone attributed electric draw and unmet sensible
        // demand across the equipment serving each zone. Cells stay null
        // when no equipment reports a value.
        for &(zone, cols) in &self.zones.multi_head_columns {
            let mut electric_w: Option<f64> = None;
            let mut unmet_heating_w: Option<f64> = None;
            let mut unmet_cooling_w: Option<f64> = None;
            for (eq_idx, eq) in inputs.equipment.iter().enumerate() {
                if inputs.step_failed[eq_idx]
                    || !eq.is_dual_mode_hvac()
                    || !eq.serves_hvac_zone(zone)
                {
                    continue;
                }
                if let Some(w) = eq.per_zone_hvac_electric_w(zone) {
                    electric_w = Some(electric_w.unwrap_or(0.0) + w);
                }
                if let Some((heating_w, cooling_w)) = eq.per_zone_unmet_sensible_w(zone) {
                    unmet_heating_w = Some(unmet_heating_w.unwrap_or(0.0) + heating_w);
                    unmet_cooling_w = Some(unmet_cooling_w.unwrap_or(0.0) + cooling_w);
                }
            }
            if let Some(idx) = cols.electric
                && let Some(w) = electric_w
            {
                writer.write(idx, w);
            }
            if let Some(idx) = cols.unmet_heating
                && let Some(w) = unmet_heating_w
            {
                writer.write(idx, w);
            }
            if let Some(idx) = cols.unmet_cooling
                && let Some(w) = unmet_cooling_w
            {
                writer.write(idx, w);
            }
        }

        // The diagnostics block: written only when the run requested the
        // diagnostics report and the frozen schema carries the block. Every
        // value is the per-step diagnostics CSV's row semantics (the zone
        // lookups default to 0.0 the same way), at full f64 precision.
        if let Some(diag) = &self.bindings.diagnostics {
            write_diagnostics_row(
                writer,
                diag,
                inputs.step_number,
                inputs.env,
                inputs.ports,
                gains,
            );
        }

        // Every report's recorder gets the row its selection projected out
        // of the union row, in the report's own column order. The
        // projections were classified at freeze; the union row's borrow
        // ends with the producers' writes above.
        // The run metrics' one path: the accumulator is fed per step from
        // the row plan's producer slots, before anything reads the row
        // onward. `None` when the run did not request metrics: the step
        // pays one branch and nothing else.
        if let Some(calculator) = metrics {
            calculator
                .accumulate_row_with_validity(writer.row(), writer.validity_words())
                .map_err(|err| {
                    HaresError::InvalidState(format!("metrics accumulation failed: {err}"))
                })?;
        }
        let needs_hybrid_adjustment = self.projections.iter().any(|projection| {
            matches!(
                projection,
                ReportProjection::Gather {
                    hybrid_adjustment: Some(_),
                    ..
                }
            )
        });
        let hybrid_pv_adjustment_w: f64 = if needs_hybrid_adjustment {
            inputs
                .equipment
                .iter()
                .zip(inputs.step_failed)
                .filter(|(_, failed)| !**failed)
                .filter_map(|(eq, _)| eq.power_attribution())
                .map(|attribution| {
                    attribution.dc_pv_to_battery_w + attribution.dc_pv_ac_generation_w
                })
                .sum()
        } else {
            0.0
        };
        for (recorder, projection) in recorders.iter_mut().zip(self.projections.iter()) {
            push_report_row(
                recorder,
                projection,
                writer,
                time_ms,
                hybrid_pv_adjustment_w,
                &mut self.projected_row_buf,
                &mut self.projected_valid_buf,
            )
            .map_err(|err| recorder_error("record push", err))?;
        }
        Ok(())
    }
}

/// Pushes one report's row to its recorder through the projection the layer
/// classified at install. An identity projection hands the union row
/// straight to the recorder (the all-valid fast path when no slot is null,
/// otherwise the packed validity words); a gather projection copies its
/// selected slots into the reused scratch buffers first. The one place the
/// step path touches a recorder.
fn push_report_row(
    recorder: &mut StreamingRecorder,
    projection: &ReportProjection,
    writer: &RowWriter<'_>,
    time_ms: i64,
    hybrid_pv_adjustment_w: f64,
    gather_row: &mut Vec<f64>,
    gather_valid: &mut Vec<bool>,
) -> std::result::Result<(), OutputError> {
    match projection {
        ReportProjection::Identity => {
            if writer.all_valid() {
                recorder.push_row_all_valid(time_ms, writer.row())
            } else {
                recorder.push_row_bits(time_ms, writer.row(), writer.validity_words())
            }
        }
        ReportProjection::Gather {
            slots,
            hybrid_adjustment,
        } => {
            gather_row.clear();
            gather_row.extend(slots.iter().map(|&slot| writer.row()[slot]));
            if let Some(adjustment) = hybrid_adjustment {
                adjustment.apply(gather_row, Unit::Kilowatt.from_si(hybrid_pv_adjustment_w));
            }
            gather_valid.clear();
            gather_valid.extend(slots.iter().map(|&slot| writer.valid(slot)));
            recorder.push_row(time_ms, gather_row, gather_valid)
        }
    }
}

/// Writes one step's diagnostics columns into the plan row: the zone
/// temperatures, the thermal ports' sensible and latent gains, the
/// electrical net from the ports, and the thermal solver's component
/// gains. The values are the per-step diagnostics CSV's row semantics
/// (a zone absent from the environment or the ports records 0.0, the same
/// default the CSV's row writer applied), at full f64 precision. Every
/// bound slot is written, valid every step.
fn write_diagnostics_row(
    writer: &mut RowWriter<'_>,
    diag: &DiagnosticsBindings,
    step: u64,
    env: &EnvironmentState,
    ports: &PortSlots,
    gains: &EnvelopeComponentGains,
) {
    writer.write(diag.step, step as f64);
    writer.write(diag.timestamp_s, env.current_time.timestamp() as f64);
    writer.write(diag.outdoor_temp_c, env.weather.outdoor_temp_c);
    for zone in &diag.zones {
        let temp = env
            .zones
            .iter()
            .find(|z| z.id == zone.zone)
            .map(|z| z.temperature_c)
            .unwrap_or(0.0);
        writer.write(zone.temp_c, temp);
        let thermal = ports.thermal.iter().find(|t| t.zone == zone.zone);
        writer.write(
            zone.thermal_gain_w,
            thermal.map_or(0.0, |t| t.heat().sensible_w()),
        );
        writer.write(
            zone.latent_gain_w,
            thermal.map_or(0.0, |t| t.heat().latent_w),
        );
    }
    // The diagnostics columns are SI watts and vars; the row writer's
    // `from_si` is the identity for both units.
    writer.write(
        diag.electrical_net_w,
        ports.electrical_totals().net_active_w(),
    );
    writer.write(
        diag.electrical_net_var,
        ports.electrical_totals().reactive_power_var,
    );
    writer.write(diag.envelope.port_radiant_w, gains.port_radiant_w);
    writer.write(diag.envelope.port_shortwave_w, gains.port_shortwave_w);
    writer.write(diag.envelope.port_convective_w, gains.port_convective_w);
    writer.write(diag.envelope.window_solar_w, gains.window_solar_w);
    writer.write(diag.envelope.opaque_solar_lwr_w, gains.opaque_solar_lwr_w);
    writer.write(diag.envelope.interior_lwr_w, gains.interior_lwr_w);
    writer.write(diag.envelope.internal_gain_w, gains.internal_gain_w);
    writer.write(diag.envelope.air_density_kg_m3, gains.air_density_kg_m3);
    writer.write(diag.envelope.ghi_w_m2, env.weather.ghi_w_m2);
}

/// The recorder error the run's step path maps: a callback failure
/// keeps its typed variant (the run names the report and stays ended),
/// every other recorder failure is an I/O error as before, prefixed
/// with the flushing context that produced it.
pub(super) fn recorder_error(context: &str, err: OutputError) -> HaresError {
    match err {
        OutputError::Callback { report, message } => HaresError::Callback { report, message },
        other => HaresError::Io(format!("{context} failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::{Array, Float64Array};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use hares_input::Destination;
    use hares_types::Unit;

    use super::*;

    fn value_schema(columns: &[&str]) -> Schema {
        let mut fields = vec![Field::new(
            "Time",
            DataType::Timestamp(TimeUnit::Millisecond, None),
            false,
        )];
        fields.extend(
            columns
                .iter()
                .map(|name| Field::new(*name, DataType::Float64, true)),
        );
        Schema::new(fields)
    }

    fn memory_recorder(schema: Schema, chunk_size: usize) -> StreamingRecorder {
        StreamingRecorder::new(schema, chunk_size, Destination::Memory).expect("memory recorder")
    }

    /// Every value column of a recorder's flushed batches as
    /// `(is_valid, bits)` rows, concatenated in flush order.
    fn recorded_columns(recorder: &StreamingRecorder, columns: usize) -> Vec<Vec<(bool, u64)>> {
        let mut out = vec![Vec::new(); columns];
        for batch in recorder.flushed_batches() {
            for (column, rows) in out.iter_mut().enumerate() {
                let array = batch
                    .column(column + 1)
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("f64 value column");
                for row in 0..array.len() {
                    rows.push((array.is_valid(row), array.value(row).to_bits()));
                }
            }
        }
        out
    }

    #[test]
    fn projection_classification_matches_the_union_row() {
        // The full row in order is the identity mapping.
        assert!(matches!(
            ReportProjection::classify(&[0, 1, 2], 3, None, false),
            ReportProjection::Identity
        ));
        // A proper subset, a reordering, and an empty projection against a
        // non-empty row all gather.
        assert!(matches!(
            ReportProjection::classify(&[0, 1], 3, None, false),
            ReportProjection::Gather { .. }
        ));
        assert!(matches!(
            ReportProjection::classify(&[2, 0], 3, None, false),
            ReportProjection::Gather { .. }
        ));
        assert!(matches!(
            ReportProjection::classify(&[], 3, None, false),
            ReportProjection::Gather { .. }
        ));
        // An empty union row is trivially the identity.
        assert!(matches!(
            ReportProjection::classify(&[], 0, None, false),
            ReportProjection::Identity
        ));
    }

    /// An identity projection and a reordered subset gather record the same
    /// cells: the identity report's columns 0..n match the gather report's
    /// selected slots, across all-valid and mixed-null steps. This exercises
    /// both recorder hand-offs an identity projection chooses between (the
    /// all-valid fast path and the packed validity words) and the gather
    /// scratch path.
    #[test]
    fn identity_and_gather_projections_record_identical_batches() {
        // The union row spans three columns; report 0 records all three in
        // order (identity), report 1 records columns 2 and 0 in that order
        // (a reordered subset: gather).
        let mut plan = RowPlan::from_resolved_projections(
            3,
            vec![Unit::None; 3],
            vec![vec![0, 1, 2], vec![2, 0]],
        );
        let mut layer = RecordingLayer::default();
        layer.install_projections(&plan, false);

        let mut recorders = vec![
            memory_recorder(value_schema(&["A", "B", "C"]), 4),
            memory_recorder(value_schema(&["C", "A"]), 4),
        ];

        // Three steps: one all-valid, one with slot 1 null, one with slots
        // 0 and 2 null. The two projections must record the same cells.
        let steps: [&[Option<f64>]; 3] = [
            &[Some(1.0), Some(2.0), Some(3.0)],
            &[Some(4.0), None, Some(6.0)],
            &[None, Some(8.0), None],
        ];
        let mut scratch_row = Vec::new();
        let mut scratch_valid = Vec::new();
        for (step, values) in steps.iter().enumerate() {
            let timestamp = step as i64 * 1_000;
            plan.begin_row(timestamp);
            let mut writer = plan.writer();
            for (slot, value) in values.iter().enumerate() {
                if let Some(value) = value {
                    writer.write(slot, *value);
                }
            }
            for (recorder, projection) in recorders.iter_mut().zip(layer.projections.iter()) {
                push_report_row(
                    recorder,
                    projection,
                    &writer,
                    timestamp,
                    0.0,
                    &mut scratch_row,
                    &mut scratch_valid,
                )
                .expect("push");
            }
        }
        for recorder in &mut recorders {
            recorder.flush_and_close().expect("close");
        }

        let identity = recorded_columns(&recorders[0], 3);
        let gather = recorded_columns(&recorders[1], 2);
        assert_eq!(identity[0].len(), 3, "one recorded row per step");
        assert_eq!(gather[0], identity[2], "gather column 0 is union slot 2");
        assert_eq!(gather[1], identity[0], "gather column 1 is union slot 0");
        assert!(
            identity[1].iter().any(|&(valid, _)| !valid),
            "the mixed-null steps must record a null through both paths"
        );
    }

    /// Appending hidden producer columns turns a formerly identity report
    /// into a gather of the frozen prefix. Plan installation reserves that
    /// gather's scratch, so its first push allocates no more than steady state.
    #[test]
    fn frozen_union_extension_gathers_without_allocating() {
        let mut plan = RowPlan::from_resolved_projections(2, vec![Unit::None; 2], vec![vec![0, 1]]);
        let mut layer = RecordingLayer::default();
        layer.install_projections(&plan, false);
        let mut recorder = memory_recorder(value_schema(&["A", "B"]), 8);

        // Warm both columns' independent null builders: the measured
        // transition isolates gather scratch from first-null allocation.
        for (timestamp, produced_slot) in [(0, 0), (500, 1)] {
            plan.begin_row(timestamp);
            let mut writer = plan.writer();
            writer.write(produced_slot, 1.0);
            push_report_row(
                &mut recorder,
                &layer.projections[0],
                &writer,
                timestamp,
                0.0,
                &mut layer.projected_row_buf,
                &mut layer.projected_valid_buf,
            )
            .expect("identity warm-up push");
        }

        plan.extend_hidden_columns(vec![Unit::None]);
        layer.install_projections(&plan, false);
        assert!(matches!(
            layer.projections[0],
            ReportProjection::Gather { .. }
        ));
        plan.begin_row(1_000);
        let writer = plan.writer();
        let before = hares_types::alloc_count::thread_allocations()
            .expect("the test allocator is installed");
        push_report_row(
            &mut recorder,
            &layer.projections[0],
            &writer,
            1_000,
            0.0,
            &mut layer.projected_row_buf,
            &mut layer.projected_valid_buf,
        )
        .expect("first gather push");
        let after = hares_types::alloc_count::thread_allocations()
            .expect("the test allocator is installed");
        assert_eq!(
            after,
            before,
            "the first gather after a hidden union extension allocated {} times",
            after - before
        );
    }

    #[cfg(feature = "observe")]
    #[test]
    fn residual_ideal_hvac_reaches_its_envelope_column() {
        let gains = EnvelopeComponentGains {
            residual_ideal_hvac_w: -4_200.0,
            ..EnvelopeComponentGains::default()
        };
        let residual = envelope_column_terms()
            .into_iter()
            .find(|(name, _)| *name == "Residual Ideal HVAC Delivered (W)")
            .map(|(_, term)| term(&gains))
            .expect("the residual ideal HVAC column has a producer");
        assert_eq!(residual, -4_200.0);
    }

    #[test]
    fn net_sensible_includes_residual_ideal_hvac_in_the_zone_heat_input() {
        let gains = EnvelopeComponentGains {
            hvac_heating_w: 500.0,
            residual_ideal_hvac_w: 4_000.0,
            ..EnvelopeComponentGains::default()
        };
        let net_sensible = envelope_column_terms()
            .into_iter()
            .find(|(name, _)| *name == "Net Sensible Heat Gain - Indoor (W)")
            .map(|(_, term)| term(&gains))
            .expect("the Indoor net-sensible column is declared");
        assert_eq!(
            net_sensible, 4_500.0,
            "the residual heats the zone and must remain in its net sensible input"
        );
    }

    #[test]
    fn net_sensible_uses_only_the_indoor_jacket_loss() {
        let gains = EnvelopeComponentGains {
            jacket_loss_w: 450.0,
            indoor_jacket_loss_w: 300.0,
            ..EnvelopeComponentGains::default()
        };
        let net_sensible = envelope_column_terms()
            .into_iter()
            .find(|(name, _)| *name == "Net Sensible Heat Gain - Indoor (W)")
            .map(|(_, term)| term(&gains))
            .expect("the Indoor net-sensible column is declared");
        assert_eq!(
            net_sensible, 300.0,
            "the all-zone jacket diagnostic must not pollute the Indoor balance"
        );
    }

    /// The Indoor net-sensible column excludes unconditioned duct losses:
    /// `duct_loss_w` is deposited into the modeled duct zone (the `DuctLoss`
    /// category), never into the indoor zone's direct injections, while the
    /// dedicated "Duct Loss Heat Gain - Indoor (W)" column still reports it.
    /// Both extractors are exercised through the same frozen term list the
    /// record path uses, so a change to either relationship fails here.
    #[test]
    fn net_sensible_excludes_duct_loss_but_the_duct_loss_column_keeps_it() {
        let gains = EnvelopeComponentGains {
            duct_loss_w: 6_000.0,
            ..EnvelopeComponentGains::default()
        };

        let value = |name: &str| {
            envelope_column_terms()
                .into_iter()
                .find(|(term_name, _)| *term_name == name)
                .map(|(_, term)| term(&gains))
                .unwrap_or_else(|| panic!("column '{name}' is declared"))
        };

        assert_eq!(
            value("Duct Loss Heat Gain - Indoor (W)"),
            6_000.0,
            "the duct-loss column reports the signed duct-zone total"
        );
        assert_eq!(
            value("Net Sensible Heat Gain - Indoor (W)"),
            0.0,
            "the Indoor net-sensible column must exclude the unconditioned duct loss"
        );
    }
}
