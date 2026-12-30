//! Pre-registered telemetry channels and slot caches for the composite model.
//!
//! Every channel is registered at initialization so the steady-state step
//! writes through dense [`hares_types::TelemetrySlotCache`] slots without hashing or
//! allocating.

use std::borrow::Cow;
use std::sync::Arc;

use hares_types::{
    Aggregation, EnumLabels, Sampling, TelemetryField, Unit, VariableKind, telemetry_keys as tk,
};

/// System-level telemetry field declarations shared by every instance.
pub fn system_telemetry_fields() -> Vec<TelemetryField> {
    vec![
        TelemetryField::power_kw(tk::ELECTRIC_KW, "Total composite electric power"),
        TelemetryField::power_kvar(
            tk::REACTIVE_POWER_KVAR,
            "Reactive power (positive = inductive/lagging), per component",
        ),
        TelemetryField::power_w(tk::THERMAL_OUTPUT_W, "Total delivered thermal power"),
        TelemetryField::power_w(
            tk::SENSIBLE_COOLING_W,
            "Delivered sensible cooling magnitude",
        ),
        TelemetryField::power_w(tk::LATENT_COOLING_W, "Delivered latent cooling magnitude"),
        TelemetryField::power_w(
            tk::COIL_SENSIBLE_COOLING_W,
            "Served sensible cooling at the coils (positive magnitude)",
        ),
        TelemetryField::power_w(
            tk::COIL_LATENT_COOLING_W,
            "Served latent cooling at the coils",
        ),
        TelemetryField::code_code(
            tk::OPERATING_MODE,
            hares_types::MODE_LABELS,
            "Operating mode code (OperatingMode::as_code)",
        ),
        TelemetryField::code_code(
            tk::SPEED_INDEX,
            &["0", "1", "2", "3"],
            "Selected compressor speed stage",
        ),
        TelemetryField::boolean(tk::DEFROST_ACTIVE, "1 when defrost correction is active"),
        TelemetryField::ratio(tk::COP, "Coefficient of performance"),
        TelemetryField::ratio(tk::RUNTIME_FRACTION, "Compressor runtime fraction [0..1]")
            .not_nullable(),
        TelemetryField::power_kw(tk::COMPRESSOR_KW, "Compressor-only electric power"),
        TelemetryField::power_kw(tk::MAIN_POWER_KW, "Main electric power"),
        TelemetryField::power_kw(tk::FAN_KW, "Indoor fan electric power").not_nullable(),
        TelemetryField::power_kw(tk::CRANKCASE_KW, "Crankcase heater electric power"),
        TelemetryField::power_kw(tk::PAN_HEATER_KW, "Condensate pan heater electric power"),
        TelemetryField::ratio(tk::PART_LOAD_RATIO, "Outdoor part-load ratio [0..1]"),
        TelemetryField::ratio(tk::PART_LOAD_FACTOR, "Outdoor cycling part-load factor"),
        TelemetryField::ratio(
            tk::MAX_CAPACITY_FRACTION,
            "External max-capacity fraction control [0..1]",
        ),
    ]
}

/// System fields with one label per configured outdoor stage. The class-level
/// declaration keeps the residential four-speed default; a typed axis with a
/// longer custom ladder gets a runtime label table instead of truncating it.
pub fn system_telemetry_fields_for_stage_count(stage_count: usize) -> Vec<TelemetryField> {
    let mut fields = system_telemetry_fields();
    let labels: Arc<[Arc<str>]> = (0..stage_count.max(1))
        .map(|index| Arc::<str>::from(index.to_string()))
        .collect();
    let speed = fields
        .iter_mut()
        .find(|field| field.name == tk::SPEED_INDEX)
        .expect("system telemetry declares speed_index");
    speed.kind = VariableKind::Enum {
        labels: EnumLabels::Runtime(labels),
    };
    fields
}

/// Runtime key names and slot caches for one head's telemetry channels.
#[derive(Clone, Debug, Default)]
pub struct HeadTelemetryKeys {
    pub thermal_output_key: String,
    pub electric_key: String,
    pub unmet_heating_key: String,
    pub unmet_cooling_key: String,
    pub delivered_coil_key: String,
    pub thermal_output_w: hares_types::TelemetrySlotCache,
    pub electric_w: hares_types::TelemetrySlotCache,
    pub unmet_heating_w: hares_types::TelemetrySlotCache,
    pub unmet_cooling_w: hares_types::TelemetrySlotCache,
    pub delivered_coil_w: hares_types::TelemetrySlotCache,
}

fn owned_power_field(name: String, description: &'static str) -> TelemetryField {
    TelemetryField {
        name: Cow::Owned(name),
        unit: Unit::Watt,
        kind: VariableKind::Power,
        aggregation: Aggregation::Mean,
        sampling: Sampling::IntervalMean,
        nullable: true,
        description: Cow::Borrowed(description),
    }
}

/// Build per-head telemetry field declarations for the ordered head IDs.
pub fn head_telemetry_fields(head_ids: &[String]) -> Vec<TelemetryField> {
    let mut fields = Vec::with_capacity(head_ids.len() * 5);
    for head_id in head_ids {
        fields.push(owned_power_field(
            head_key(head_id, "thermal_output_w"),
            "Head delivered thermal power",
        ));
        fields.push(owned_power_field(
            head_key(head_id, "electric_w"),
            "Head attributed metered electric power",
        ));
        fields.push(owned_power_field(
            head_key(head_id, "unmet_heating_w"),
            "Head unmet sensible heating demand",
        ));
        fields.push(owned_power_field(
            head_key(head_id, "unmet_cooling_w"),
            "Head unmet sensible cooling demand",
        ));
        fields.push(owned_power_field(
            head_key(head_id, "delivered_coil_w"),
            "Head delivered total coil capacity",
        ));
    }
    fields
}

/// Build the complete telemetry declaration list for the ordered head IDs.
pub fn all_telemetry_fields(head_ids: &[String]) -> Vec<TelemetryField> {
    let mut fields = system_telemetry_fields();
    fields.extend(head_telemetry_fields(head_ids));
    fields
}

/// Build complete declarations with labels for every configured stage.
pub fn all_telemetry_fields_for_stage_count(
    head_ids: &[String],
    stage_count: usize,
) -> Vec<TelemetryField> {
    let mut fields = system_telemetry_fields_for_stage_count(stage_count);
    fields.extend(head_telemetry_fields(head_ids));
    fields
}

/// Build per-head telemetry key names and slot caches.
pub fn build_head_telemetry_keys(head_ids: &[String]) -> Vec<HeadTelemetryKeys> {
    head_ids
        .iter()
        .map(|head_id| HeadTelemetryKeys {
            thermal_output_key: head_key(head_id, "thermal_output_w"),
            electric_key: head_key(head_id, "electric_w"),
            unmet_heating_key: head_key(head_id, "unmet_heating_w"),
            unmet_cooling_key: head_key(head_id, "unmet_cooling_w"),
            delivered_coil_key: head_key(head_id, "delivered_coil_w"),
            ..Default::default()
        })
        .collect()
}

fn head_key(head_id: &str, suffix: &str) -> String {
    format!("multi_head_{head_id}_{suffix}")
}

/// System-level telemetry slot caches.
#[derive(Debug, Default)]
pub struct MultiHeadTelemetryCaches {
    pub electric_kw: hares_types::TelemetrySlotCache,
    pub reactive_power_kvar: hares_types::TelemetrySlotCache,
    pub thermal_output_w: hares_types::TelemetrySlotCache,
    pub sensible_cooling_w: hares_types::TelemetrySlotCache,
    pub latent_cooling_w: hares_types::TelemetrySlotCache,
    pub coil_sensible_cooling_w: hares_types::TelemetrySlotCache,
    pub coil_latent_cooling_w: hares_types::TelemetrySlotCache,
    pub operating_mode: hares_types::TelemetrySlotCache,
    pub speed_index: hares_types::TelemetrySlotCache,
    pub defrost_active: hares_types::TelemetrySlotCache,
    pub cop: hares_types::TelemetrySlotCache,
    pub runtime_fraction: hares_types::TelemetrySlotCache,
    pub compressor_kw: hares_types::TelemetrySlotCache,
    pub main_power_kw: hares_types::TelemetrySlotCache,
    pub fan_kw: hares_types::TelemetrySlotCache,
    pub crankcase_kw: hares_types::TelemetrySlotCache,
    pub pan_heater_kw: hares_types::TelemetrySlotCache,
    pub part_load_ratio: hares_types::TelemetrySlotCache,
    pub part_load_factor: hares_types::TelemetrySlotCache,
    pub max_capacity_fraction: hares_types::TelemetrySlotCache,
}
