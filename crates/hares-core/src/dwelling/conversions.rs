//! Conversion helpers between I/O types and envelope/equipment types.
//!
//! The override merge's three-state semantics (absent, `null`, a value),
//! one table for every reader in this module and the ones it calls:
//!
//! | the channel | absent | `null` | a value |
//! |---|---|---|---|
//! | The equipment-override layers on a typed config (the wildcard, the equipment's class entry, its instance-qualified entry, the spec's parameter bag) | falls through to the layer beneath, else the resolution's value | the field's serde-defined null state: absent for an `Option`, or an explicit disable for the dehumidifier's nested operating-limit option; it never shadows another field and is never refused | the value, schema-validated at the merge that lands it |
//! | The shadow readers (the setpoint-source removal, the ideal-fraction removal, the efficiency reject, the stage-scalar reject) | nothing to remove or refuse | removes nothing, refuses nothing: each reads the layers' effective value (the highest layer's last word, a null included, then the layer beneath, then the resolution's value), not a layer's key presence or the walk's intermediate state | removes the shadowed channel, refuses the shadowed override naming both fields |
//! | The same layers on a raw-parameter load | falls through | refused: a `null` holds no kind a load reads, and a mistyped value may not run the load's default silently | the value, kind-checked |
//! | The reserved override objects (`zip`, `envelope`, `natural_ventilation`) | the base stands (the sidecar, the class defaults, the unit scales, the default policy) | refused: a `null` is not a value those structs deserialize from | field-wise merged, bounds-validated |
//! | The scenario record's two channels (the sampled overrides, the patches) | the settings pass through | unreachable: a sampled value is a finite f64 (the sampler refuses the rest) | the value |
//!
//! One representative per class is pinned:
//!
//! - the typed channel's unset: `a_null_constant_does_not_shadow_the_schedule_source`
//!   and the UEF null probe in `a_shadowed_tankless_uef_override_is_rejected`;
//! - the shadow readers: `a_null_constant_in_the_own_layer_unsets_the_wildcards_and_keeps_the_source`
//!   and `a_null_ideal_fraction_does_not_remove_the_other_channel`;
//! - the stage-scalar reader: `a_stage_table_override_lands_per_stage_and_a_null_table_frees_the_scalar`;
//! - the raw channel: `a_parameter_value_no_config_holds_is_rejected`;
//! - the reserved objects: `zip_override_non_numeric_value_is_hard_error`
//!   and `envelope_scales_described_with_bounds`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, FixedOffset};
use hares_envelope::{
    ExteriorTarget, HUMIDITY_PAYLOAD_ALPHA_OFFSET, HUMIDITY_PAYLOAD_STRIDE,
    HUMIDITY_PAYLOAD_W_NEW_OFFSET, HUMIDITY_PAYLOAD_ZONE_ID_OFFSET, ZoneInput,
};
use hares_equipment::{ConfigPayload, EquipmentConfig, config::ConfigValue};
use hares_input::{Building, EnvelopeScales};
use hares_types::{
    Conditioning, DomainUpdate, EnvironmentState, ExecutionStage, HaresError, SpaceKind,
    TelemetrySlotCache, ZoneId, ZoneRef,
};
use serde_json::{Map, Value};

use super::Result;
#[cfg(test)]
pub(super) use super::envelope_lut::building_to_boundary_inputs;

/// Convert building zones to envelope-crate ZoneInput.
///
/// Every zone's air capacitance takes the building's one temperature
/// capacitance multiplier, as OS-HPXML applies its
/// `ZoneCapacitanceMultiplier:ResearchSpecial` to all zones
/// (simcontrols.rb:27-28) alongside the furniture and partition-wall
/// InternalMass it also models (constructions.rb:1817, 1835).
pub fn building_to_zone_inputs(building: &Building, n_zones: usize) -> Vec<ZoneInput> {
    (0..n_zones)
        .map(|idx| {
            let zone = building.zones.get(idx);
            ZoneInput {
                floor_area_m2: zone.and_then(|z| z.floor_area_m2),
                volume_m3: zone.and_then(|z| z.volume_m3),
                temperature_capacitance_multiplier: building.temperature_capacitance_multiplier,
            }
        })
        .collect()
}

/// Derive a non-default partition finish's RC layers from the loaded
/// `Interior Wall,Standard` rows the boundary resolved.
///
/// The row is the face/core/face stack the shipped `Envelope Materials.csv`
/// declares: `BareStud` keeps the core alone, and `GypsumBoard` scales each
/// face's resistance and capacitance from the row's own thickness to the
/// declared thickness. Every value comes from the loaded rows, so an
/// override drives the default, non-default, and bare-stud shapes alike.
/// Fails closed naming the boundary when the row is not the expected
/// three-layer stack or a face carries no usable thickness.
pub(super) fn derive_partition_finish_layers(
    boundary_id: &str,
    finish: hares_input::hpxml::PartitionWallFinish,
    layers: &[hares_input::PrecomputedLayer],
) -> Result<Vec<hares_envelope::PrecomputedRCLayer>> {
    use hares_input::hpxml::PartitionWallFinish;

    if layers.len() != 3 {
        return Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}': the Interior Wall partition construction resolved {} \
             layers; a non-default partition finish derives from the three-layer \
             face/core/face stack",
            layers.len()
        )));
    }
    match finish {
        PartitionWallFinish::BareStud => Ok(vec![hares_envelope::PrecomputedRCLayer {
            resistance_m2_k_w: layers[1].resistance_m2_k_w,
            capacitance_kj_m2_k: layers[1].capacitance_kj_m2_k,
        }]),
        PartitionWallFinish::GypsumBoard { thickness_m } => {
            if !(thickness_m.is_finite() && thickness_m > 0.0) {
                return Err(HaresError::Dwelling(format!(
                    "boundary '{boundary_id}': the partition gypsum thickness {thickness_m} m \
                     must be finite and positive"
                )));
            }
            let mut derived = Vec::with_capacity(3);
            for (idx, layer) in layers.iter().enumerate() {
                if idx == 1 {
                    derived.push(hares_envelope::PrecomputedRCLayer {
                        resistance_m2_k_w: layer.resistance_m2_k_w,
                        capacitance_kj_m2_k: layer.capacitance_kj_m2_k,
                    });
                    continue;
                }
                let row_thickness = layer
                    .thickness_m
                    .filter(|t| t.is_finite() && *t > 0.0)
                    .ok_or_else(|| {
                        HaresError::Dwelling(format!(
                            "boundary '{boundary_id}': the Interior Wall partition face has no \
                             usable 'Thickness (m)' in Envelope Materials.csv, so the declared \
                             gypsum thickness cannot be applied"
                        ))
                    })?;
                let scale = thickness_m / row_thickness;
                let r = layer.resistance_m2_k_w * scale;
                let c = layer.capacitance_kj_m2_k * scale;
                if !(r.is_finite() && c.is_finite()) {
                    return Err(HaresError::Dwelling(format!(
                        "boundary '{boundary_id}': scaling the Interior Wall partition face to \
                         {thickness_m} m overflows the row's resistance or capacitance"
                    )));
                }
                derived.push(hares_envelope::PrecomputedRCLayer {
                    resistance_m2_k_w: r,
                    capacitance_kj_m2_k: c,
                });
            }
            Ok(derived)
        }
    }
}

/// Map a derived zone lookup type to its film-coefficient `ZoneLabel`.
///
/// An unrecognised zone type is an error naming the boundary and the input's
/// text: no label may be substituted for a location the input does not name.
pub(crate) fn zone_type_to_label(
    boundary_id: &str,
    zt: &hares_input::hpxml::ZoneType,
) -> Result<hares_physics::film_coefficients::ZoneLabel> {
    use hares_input::hpxml::ZoneType;
    use hares_physics::film_coefficients::ZoneLabel;
    Ok(match zt {
        ZoneType::Conditioned => ZoneLabel::Conditioned,
        ZoneType::Attic => ZoneLabel::Attic,
        ZoneType::Garage => ZoneLabel::Garage,
        ZoneType::Foundation => ZoneLabel::Foundation,
        ZoneType::Ground => ZoneLabel::Ground,
        ZoneType::Adjacent => ZoneLabel::Conditioned,
        ZoneType::Outdoor => ZoneLabel::Outdoor,
        ZoneType::Other(raw) => {
            return Err(HaresError::Dwelling(format!(
                "boundary '{boundary_id}': unrecognised zone type '{raw}'; no zone label \
                 may be substituted for a location the input does not name"
            )));
        }
    })
}

/// The legacy zone type a boundary endpoint resolves to, for construction
/// lookup and film-label resolution.
///
/// A modelled endpoint resolves through the building's zone list by exact
/// canonical key and reports that zone's derived lookup type; a missing key
/// fails closed naming the boundary and key. `ZoneRef::Other` fails closed
/// naming the boundary and the unrecognised input text. `Adiabatic` reports
/// the legacy `Adjacent` marker so the endpoint-pair normalizer can map it to
/// the other side's modelled type, preserving the legacy adiabatic rewrite
/// semantics without collapsing distinct modelled zones.
fn endpoint_zone_type(
    building: &Building,
    boundary_id: &str,
    zone_ref: &ZoneRef,
    side: &str,
) -> Result<hares_input::hpxml::ZoneType> {
    use hares_input::hpxml::ZoneType;
    match zone_ref {
        ZoneRef::Modelled(key) => building
            .zone_by_key(key)
            .map(|zone| zone.derived_zone_type())
            .ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "boundary '{boundary_id}': {side} zone key '{key}' names no modelled zone"
                ))
            }),
        ZoneRef::Outdoor => Ok(ZoneType::Outdoor),
        ZoneRef::Ground => Ok(ZoneType::Ground),
        ZoneRef::Adiabatic => Ok(ZoneType::Adjacent),
        ZoneRef::Other(raw) => Err(HaresError::Dwelling(format!(
            "boundary '{boundary_id}': unrecognised {side} zone text '{raw}'; no zone may be \
             substituted for a location the input does not name"
        ))),
    }
}

/// The pair of legacy zone types a boundary's endpoints resolve to, with an
/// adiabatic endpoint mapped to the other side's modelled type (the legacy
/// party-surface normalization).
pub(crate) fn boundary_endpoint_zone_types(
    building: &Building,
    boundary: &hares_input::hpxml::Boundary,
) -> Result<(hares_input::hpxml::ZoneType, hares_input::hpxml::ZoneType)> {
    use hares_input::hpxml::ZoneType;
    let interior = endpoint_zone_type(building, &boundary.id, &boundary.interior, "interior")?;
    let exterior = endpoint_zone_type(building, &boundary.id, &boundary.exterior, "exterior")?;
    Ok(match (interior, exterior) {
        (ZoneType::Adjacent, ZoneType::Adjacent) => {
            let mut conditioned = building.zones.iter().filter(|zone| {
                zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
            });
            match (conditioned.next(), conditioned.next()) {
                (Some(_), None) => (ZoneType::Conditioned, ZoneType::Conditioned),
                _ => {
                    return Err(HaresError::Dwelling(format!(
                        "boundary '{}': both endpoints are legacy adjacent labels; they can \
                         bind to the sole conditioned indoor zone only when the building declares \
                         exactly one, and this building does not",
                        boundary.id
                    )));
                }
            }
        }
        (ZoneType::Adjacent, ext) => (ext.clone(), ext),
        (int, ZoneType::Adjacent) => (int.clone(), int),
        (int, ext) => (int, ext),
    })
}

/// Whether a boundary is a partition between two distinct modelled indoor
/// zones. Such a boundary presents a real face to each zone with interior
/// still-air convective films on both sides.
pub(crate) fn boundary_is_indoor_interzone(
    building: &Building,
    interior_zone_idx: usize,
    exterior: ExteriorTarget,
) -> bool {
    let ExteriorTarget::Zone(exterior_zone_idx) = exterior else {
        return false;
    };
    if exterior_zone_idx == interior_zone_idx {
        return false;
    }
    let indoor = |idx: usize| {
        building
            .zones
            .get(idx)
            .is_some_and(|zone| zone.kind == SpaceKind::Indoor)
    };
    indoor(interior_zone_idx) && indoor(exterior_zone_idx)
}

/// The outward (tilt, azimuth) of the face opposite a boundary's zone-facing
/// face, in the HPXML tilt/azimuth convention (tilt from horizontal, azimuth
/// of the outward normal clockwise from north). The opposite normal flips the
/// tilt about horizontal and rotates the azimuth by 180 degrees.
pub(crate) fn opposite_face_normal(tilt_deg: f64, azimuth_deg: f64) -> (f64, f64) {
    (180.0 - tilt_deg, (azimuth_deg + 180.0).rem_euclid(360.0))
}

/// The solver zone index of the boundary's interior endpoint.
///
/// A modelled endpoint resolves by exact canonical key: two conditioned
/// indoor zones with distinct keys never collapse onto one index. An
/// adiabatic interior endpoint resolves through the other side's modelled
/// zone (both-adiabatic falls back to the one conditioned indoor zone and
/// fails closed when that is absent or ambiguous). Unknown keys and
/// [`ZoneRef::Other`] fail closed naming the boundary and endpoint.
pub(crate) fn resolve_interior_zone_idx(
    building: &Building,
    boundary: &hares_input::hpxml::Boundary,
    n_zones: usize,
) -> Result<usize> {
    let key = match (&boundary.interior, &boundary.exterior) {
        (ZoneRef::Modelled(key), _) => key,
        (ZoneRef::Adiabatic, ZoneRef::Modelled(key)) => key,
        (ZoneRef::Adiabatic, ZoneRef::Adiabatic) => {
            let mut conditioned = building.zones.iter().enumerate().filter(|(_, zone)| {
                zone.kind == SpaceKind::Indoor && zone.conditioning == Conditioning::Conditioned
            });
            return match (conditioned.next(), conditioned.next()) {
                (Some((idx, _)), None) => Ok(idx),
                _ => Err(HaresError::Dwelling(format!(
                    "boundary '{}': an adiabatic interior endpoint on an adiabatic exterior \
                     endpoint needs exactly one conditioned indoor zone to bind to",
                    boundary.id
                ))),
            };
        }
        (ZoneRef::Adiabatic, other) => {
            return Err(HaresError::Dwelling(format!(
                "boundary '{}': an adiabatic interior endpoint needs a modelled exterior zone, \
                 got {other}",
                boundary.id
            )));
        }
        (ZoneRef::Outdoor, _) => {
            return Err(HaresError::Dwelling(format!(
                "boundary '{}': outdoor is not a valid interior endpoint",
                boundary.id
            )));
        }
        (ZoneRef::Ground, _) => {
            return Err(HaresError::Dwelling(format!(
                "boundary '{}': ground is not a valid interior endpoint",
                boundary.id
            )));
        }
        (ZoneRef::Other(raw), _) => {
            return Err(HaresError::Dwelling(format!(
                "boundary '{}': unrecognised interior zone text '{raw}'; no zone may be \
                 substituted for a location the input does not name",
                boundary.id
            )));
        }
    };
    building.zone_index_by_key(key).ok_or_else(|| {
        HaresError::Dwelling(format!(
            "boundary '{}': interior zone key '{key}' names no modelled zone (n_zones={n_zones})",
            boundary.id
        ))
    })
}

/// Log an `info` message when multiple zones share the same space kind,
/// indicating that boundary resolution addresses zones by canonical key rather
/// than by kind.
pub(crate) fn check_multi_unit_zones(building: &Building) {
    let has_duplicate_kind = building.zones.iter().enumerate().any(|(i, zi)| {
        building
            .zones
            .iter()
            .skip(i + 1)
            .any(|zj| zi.kind == zj.kind)
    });
    if has_duplicate_kind {
        tracing::info!(
            n_zones = building.zones.len(),
            "Multiple zones share one space kind; boundary resolution addresses zones by \
             canonical zone key"
        );
    }
}

pub(crate) fn resolve_exterior(
    building: &Building,
    boundary: &hares_input::hpxml::Boundary,
    n_zones: usize,
) -> Result<ExteriorTarget> {
    match &boundary.exterior {
        ZoneRef::Outdoor => Ok(ExteriorTarget::Outdoor),
        ZoneRef::Ground => Ok(ExteriorTarget::Ground),
        ZoneRef::Adiabatic => {
            let idx = resolve_interior_zone_idx(building, boundary, n_zones)?;
            Ok(ExteriorTarget::Zone(idx))
        }
        ZoneRef::Modelled(key) => {
            let idx = building.zone_index_by_key(key).ok_or_else(|| {
                HaresError::Dwelling(format!(
                    "boundary '{}': exterior zone key '{key}' names no modelled zone",
                    boundary.id
                ))
            })?;
            Ok(ExteriorTarget::Zone(idx))
        }
        ZoneRef::Other(raw) => Err(HaresError::Dwelling(format!(
            "boundary '{}': unrecognised exterior zone text '{raw}'; no zone may be \
             substituted for a location the input does not name",
            boundary.id
        ))),
    }
}

/// The interior-face tilt [°] a boundary presents to the solver: the declared
/// value when present, else the boundary type's default, with a
/// `FloorOrCeiling = ceiling` override for a floor whose interior zone lies
/// below it. The envelope's film conversion uses this default only for a
/// plain tiltless slab, whose buoyancy threshold needs the horizontal film;
/// non-slab film conversion keeps its established behavior.
pub(crate) fn interior_face_tilt(boundary: &hares_input::hpxml::Boundary) -> f64 {
    use hares_input::hpxml::{BoundaryType, building::FloorOrCeiling};
    let tilt = boundary.tilt_deg.unwrap_or(match boundary.boundary_type {
        BoundaryType::Roof | BoundaryType::Skylight => 0.0,
        BoundaryType::Slab | BoundaryType::Floor => 180.0,
        _ => 90.0,
    });
    match boundary.floor_or_ceiling {
        Some(FloorOrCeiling::Ceiling) => 0.0,
        _ => tilt,
    }
}

pub(crate) fn chrono_to_std_duration(duration: Duration) -> Result<StdDuration> {
    let millis = duration.num_milliseconds();
    if millis <= 0 {
        return Err(HaresError::Io(format!(
            "time resolution must be positive, got {millis} ms"
        )));
    }
    let ms_u64 = u64::try_from(millis)
        .map_err(|_| HaresError::Io("failed converting duration to u64 ms".to_string()))?;
    Ok(StdDuration::from_millis(ms_u64))
}

pub fn stage_rank(stage: ExecutionStage) -> u8 {
    match stage {
        ExecutionStage::Independent => 0,
        ExecutionStage::Electrical => 1,
        ExecutionStage::Thermal => 2,
        ExecutionStage::EnvelopeResolution => 3,
    }
}

pub(crate) fn apply_thermal_update_to_zones(env: &mut EnvironmentState, update: &DomainUpdate) {
    for &(zone_id, temp_c) in &update.zone_temperatures_c {
        if let Some(zone) = env.zones.iter_mut().find(|z| z.id == zone_id) {
            zone.temperature_c = temp_c;
        }
    }
}

/// Per-zone slot caches for the humidity solver's semi-implicit alpha
/// telemetry, aligned with the environment's zone list.
///
/// The zone id rides with each cache so a reordered or replaced zone list
/// (a checkpoint restore, a rebuilt environment) resets the cache instead
/// of writing the slot of the zone that used to occupy the position. The
/// vector is reused across steps, so the steady state formats no key and
/// hashes nothing.
#[derive(Debug, Default)]
pub(crate) struct ZoneAlphaTelemetryCaches {
    entries: Vec<(ZoneId, TelemetrySlotCache)>,
}

impl ZoneAlphaTelemetryCaches {
    /// Aligns the cache list with `zone_count` zones: truncating a shortened
    /// list and appending fresh (generation-0) caches for new zones. A fresh
    /// cache never matches a live schema, so it refreshes on its first use.
    fn sync(&mut self, zone_count: usize) {
        self.entries.truncate(zone_count);
        self.entries
            .resize_with(zone_count, || (ZoneId(0), TelemetrySlotCache::default()));
    }

    /// The cache for the zone at `index`, reset when a different zone now
    /// occupies the position.
    fn entry(&mut self, index: usize, zone_id: ZoneId) -> &mut TelemetrySlotCache {
        let entry = &mut self.entries[index];
        if entry.0 != zone_id {
            entry.0 = zone_id;
            entry.1 = TelemetrySlotCache::default();
        }
        &mut entry.1
    }
}

pub(crate) fn apply_humidity_update_to_zones(
    env: &mut EnvironmentState,
    update: &DomainUpdate,
    key_scratch: &mut String,
    alpha_caches: &mut ZoneAlphaTelemetryCaches,
) {
    let Some(payload) = &update.custom_payload else {
        return;
    };
    // The alpha telemetry map lives in the environment's map across steps:
    // its entry is taken out and put back today only to update it in
    // place, so the in-place reads and writes below hold the same map
    // content without the per-step remove/insert (whose reinsertion key
    // was a fresh `String` every step) and without the fresh
    // `format!`-built per-zone keys (built in the caller's reused
    // scratch instead; a zone's key is registered only the first time
    // that zone reports).
    if !env
        .equipment_telemetry
        .contains_key(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
    {
        env.equipment_telemetry.insert(
            hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY.to_string(),
            hares_types::Telemetry::default(),
        );
    }
    alpha_caches.sync(env.zones.len());
    let alpha_telemetry = env
        .equipment_telemetry
        .get_mut(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
        .expect("the alpha telemetry entry was just seeded when absent");
    for chunk in payload.as_chunks::<HUMIDITY_PAYLOAD_STRIDE>().0 {
        let zone_raw = chunk[HUMIDITY_PAYLOAD_ZONE_ID_OFFSET];
        let humidity_ratio = chunk[HUMIDITY_PAYLOAD_W_NEW_OFFSET];
        let alpha = chunk[HUMIDITY_PAYLOAD_ALPHA_OFFSET];
        // The condensation mass and flag slots complete the canonical record;
        // the moisture invariant reads the solver's committed condensation
        // state directly rather than these slots. Relative humidity and
        // wet-bulb are derived on read from the committed humidity ratio.

        if !zone_raw.is_finite() || zone_raw < 0.0 || zone_raw > f64::from(u16::MAX) {
            continue;
        }
        let zone_id = ZoneId(zone_raw as u16);
        let zone_index = env.zones.iter_mut().position(|z| z.id == zone_id);
        if let Some(index) = zone_index {
            env.zones[index].humidity_ratio = humidity_ratio;
        }
        // A steady-state finite alpha resolves its slot from the aligned
        // cache with no key formatting and no hashing. A miss (first write
        // for a zone), a stale cache (a schema change), or a non-finite
        // alpha formats the key and routes through `set_cached`, whose
        // registration, latching, and logging are exactly `set_or_register`'s.
        match zone_index {
            Some(index) => {
                let cache = alpha_caches.entry(index, zone_id);
                if !alpha_telemetry.try_set_cached(cache, alpha) {
                    write_alpha_key(key_scratch, zone_id);
                    alpha_telemetry.set_cached(cache, key_scratch.as_str(), alpha);
                }
            }
            None => {
                // No environment zone carries the id: the payload still
                // publishes the alpha, so the write falls back to the
                // formatted key with no cache to align to.
                write_alpha_key(key_scratch, zone_id);
                alpha_telemetry.set_or_register(key_scratch.as_str(), alpha);
            }
        }
    }
}

/// Builds `humidity_semi_implicit_alpha_zone_N` in the caller's reused
/// scratch.
fn write_alpha_key(key_scratch: &mut String, zone_id: ZoneId) {
    use std::fmt::Write as _;
    key_scratch.clear();
    let _ = write!(
        key_scratch,
        "{}_zone_{}",
        hares_types::telemetry_keys::HUMIDITY_SEMI_IMPLICIT_ALPHA,
        zone_id.0
    );
}

pub(crate) fn equipment_config_from_spec(
    spec: &hares_input::EquipmentSpec,
) -> Result<EquipmentConfig> {
    if let Some(typed) = &spec.typed_config {
        // Typed payloads are #[serde(deny_unknown_fields)], so ZIP parameters
        // travel in the sidecar instead of the payload. Prefer the spec's
        // zip_params (the defaults/zip_parameters.toml lookup); keep any
        // sidecar already present on the typed config when the spec carries
        // none.
        let zip = spec.zip_params.or(typed.zip);
        return spec_config_from_typed(
            typed,
            spec,
            zip,
            hares_input::hpxml::OverrideLayers::default(),
        );
    }

    // A parameter a load reads must hold the kind it reads it as: any other
    // value (a string for a number, a null, an object) would read as absent
    // and run the load on its default. Other keys are the resolver's own
    // state, which the load does not read.
    let params = hares_equipment::raw_params_for_class(&spec.name);
    let lookup = |name: &str| spec.parameters.get(name);
    let mut raw_config: HashMap<String, ConfigValue> =
        HashMap::with_capacity(spec.parameters.len());
    for (key, value) in &spec.parameters {
        let config_value = json_value_to_config_value(value);
        if let Some(param) = params.and_then(|params| params.param(key, &lookup))
            && !config_value
                .as_ref()
                .is_some_and(|config_value| param.kind.holds(config_value))
        {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: spec.instance_name.as_ref().unwrap_or(&spec.name).clone(),
                key: key.clone(),
                reason: format!("must be {}, got {value}", param.kind.describe()),
            });
        }
        if let Some(config_value) = config_value {
            raw_config.insert(key.clone(), config_value);
        }
    }

    let display_name = spec.instance_name.as_ref().unwrap_or(&spec.name).clone();
    let mut cfg = EquipmentConfig::raw(display_name, spec.name.clone(), raw_config);
    // ZIP parameters travel exclusively in the sidecar for raw and typed
    // equipment alike; `hares_equipment::resolve_zip` is the single consumer.
    cfg.zip = spec.zip_params;
    cfg.electrical_bus_id = spec.electrical_bus_id.unwrap_or(hares_types::BusId::MAIN);
    // The HPXML per-axis source-sequence rank travels in the sidecar so the
    // sequential-allocation planner can order a multi-system group.
    cfg.hvac_sequence_rank = spec.hvac_sequence_rank;
    cfg.hvac_cooling_sequence_rank = spec.hvac_cooling_sequence_rank;
    cfg.hvac_is_backup = spec.hvac_is_backup;
    cfg.source_system_id = spec.system_id.clone();
    cfg.distribution_system_idref = spec.distribution_system_idref.clone();
    Ok(cfg)
}

/// Land a spec's own typed overrides onto its typed payload as an override
/// layer, one key at a time, validating the payload against its typed
/// struct as each key lands.
///
/// This is the blueprint entrance's spec-level override channel: a
/// caller-built spec carries its overrides in
/// [`hares_input::EquipmentSpec::typed_overrides`], deliberately apart from
/// the parameter bag (the bag mixes the resolver's machinery keys with the
/// serialized payload and cannot diagnose a caller's typo), and every
/// override lands on the payload whether or not the payload's serialized
/// data carries the field: an override of an unset optional reaches the
/// schema. The conversion paths then read the landed payload as
/// the one config generation. The bag keeps the one encoding its producer
/// writes (the Python builders' human fuel spellings ("natural gas",
/// "electric"), the HPXML resolvers' raw text), and the landing translates
/// it into the canonical vocabulary the payload's serde deserializer
/// reads: a raw-text value the shared fuel parser can read lands in its
/// canonical form ("Gas"). A value that neither lands nor normalizes fails
/// the build naming the equipment, the field, and the offending value.
///
/// An override key the payload's schema does not read is an error naming
/// the equipment and the field: the bag is never consulted for overrides,
/// so nothing else can be mistaken for one. The reserved `equipment_id`
/// is the identity channel the assembly's assignment pass and the
/// four-way malformed-id classifier own, and a spec-bag id (malformed
/// included) must keep reaching that classifier, whose diagnosis names
/// the channel and the value.
///
/// A raw spec has no payload to land on and is returned unchanged: its
/// bag IS its config.
pub(crate) fn apply_spec_bag_to_typed_config(spec: &mut hares_input::EquipmentSpec) -> Result<()> {
    let Some(typed) = spec.typed_config.as_mut() else {
        return Ok(());
    };
    let (type_name, current) = match &typed.payload {
        ConfigPayload::Typed {
            type_name, data, ..
        } => (type_name.clone(), data.clone()),
        _ => return Ok(()),
    };
    let mut landed = match current {
        Value::Object(obj) => obj,
        _ => {
            return Err(HaresError::Equipment(format!(
                "equipment '{}': its typed payload's data is not a JSON object and \
                 cannot carry the spec's parameter overrides",
                spec.name
            )));
        }
    };
    let before = landed.clone();
    land_spec_parameters(&mut landed, spec, &type_name)?;
    if landed == before {
        // Nothing landed: the payload is the caller's own, unchanged, and
        // keeps the init-time semantics it always had (a payload the init
        // rejects fails there, stopping construction).
        return Ok(());
    }
    if let ConfigPayload::Typed { data, .. } = &mut spec
        .typed_config
        .as_mut()
        .expect("the typed config existed above and cannot have been removed in between")
        .payload
    {
        *data = Value::Object(landed);
    }
    Ok(())
}

/// Merge a spec's own typed overrides onto a typed payload's data as an
/// override layer, one key at a time.
///
/// An override key lands whether or not the payload's serialized data
/// carries it: the schema decides. Three key classes never land:
///
/// - `equipment_id`: the identity channel the assembly's assignment pass
///   and the four-way malformed-id classifier own.
/// - A key the payload's schema does not read: an error naming the
///   equipment and the key. The probe is the schema itself
///   ([`hares_equipment::typed_payload_reads`]), so an unset optional
///   (`Option` skipped in the serialized payload) is overridable while a
///   typo is rejected.
///
/// Each landing is validated against the typed struct before it is kept,
/// so the error for a rejected value names the field that failed (serde's
/// own path when the payload's schema can report one, the bag key when the
/// flattened heat-pump configs' schema cannot).
///
/// A raw-text value the shared fuel parser can read lands in its canonical
/// form: the bags' fuel vocabulary is the human/HPXML spelling the Python
/// builders and HPXML resolvers write (and the raw channel parses), while
/// the payload's serde deserializer reads only the canonical spellings. The
/// schema gates the normalization: a normalized form is kept only when the
/// payload then validates against it.
fn land_spec_parameters(
    landed: &mut Map<String, Value>,
    spec: &hares_input::EquipmentSpec,
    type_name: &str,
) -> Result<()> {
    let display_name = spec.effective_instance_name();
    let bag_layers = hares_input::hpxml::OverrideLayers {
        wildcard: None,
        class: None,
        instance: Some((display_name, &spec.typed_overrides)),
    };
    for (key, value) in &spec.typed_overrides {
        if key.as_str() == hares_equipment::config::KEY_EQUIPMENT_ID {
            continue;
        }
        reject_shadowed_wh_efficiency(type_name, landed, bag_layers, key, value, display_name)?;
        reject_shadowed_stage_scalar(type_name, landed, bag_layers, key, value, display_name)?;
        let reads =
            hares_equipment::typed_payload_reads(type_name, landed, key, value).map_err(|err| {
                HaresError::Equipment(format!(
                    "equipment '{display_name}': its typed config type '{type_name}' \
                     is not registered, so the override '{key}' cannot be checked: {err}"
                ))
            })?;
        if !reads {
            return Err(HaresError::InvalidEquipmentParameter {
                equipment: display_name.to_string(),
                key: key.clone(),
                reason: format!(
                    "no field of the equipment's typed config '{type_name}' reads \
                     this key; the parameter bag's machinery keys are not overrides"
                ),
            });
        }
        let mut trial = landed.clone();
        let single: Map<String, Value> = [(key.clone(), value.clone())].into_iter().collect();
        hares_input::hpxml::nested_update(&mut trial, &single);
        if key == SETPOINT_OBJECT_KEY {
            replace_named_setpoint_sources(&mut trial, value);
        }
        if trial == *landed {
            // The override agrees with the payload: nothing to land, and the
            // payload keeps the init-time semantics it always had.
            continue;
        }
        match hares_equipment::validate_typed_payload_detailed(
            type_name,
            &Value::Object(trial.clone()),
        ) {
            Ok(()) => *landed = trial,
            Err(failure) => {
                let normalized_retry = match value
                    .as_str()
                    .and_then(hares_equipment::normalize_enum_text)
                {
                    Some(canonical) if canonical != *value => {
                        let mut retry = landed.clone();
                        let canonical_single: Map<String, Value> =
                            [(key.clone(), canonical)].into_iter().collect();
                        hares_input::hpxml::nested_update(&mut retry, &canonical_single);
                        match hares_equipment::validate_typed_payload_detailed(
                            type_name,
                            &Value::Object(retry.clone()),
                        ) {
                            Ok(()) => Some(retry),
                            Err(_) => None,
                        }
                    }
                    _ => None,
                };
                match normalized_retry {
                    Some(retry) => *landed = retry,
                    None => {
                        return Err(HaresError::Equipment(format!(
                            "equipment '{display_name}': its typed config rejected the spec's \
                             parameters: '{}': {}",
                            failure.path.unwrap_or_else(|| key.to_string()),
                            failure.message,
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Check the composite's declared zone bindings after every override layer.
fn validate_effective_multi_head_zone_keys(
    spec: &hares_input::EquipmentSpec,
    type_name: &str,
    data: &Value,
) -> Result<()> {
    if type_name != "Multi Head Mini Split" || spec.head_zone_keys.is_empty() {
        // Schema samples carry no declaration binding. Real assemblies require
        // at least two keys during blueprint validation before reaching here.
        return Ok(());
    }
    let display_name = spec.effective_instance_name();
    let config: hares_equipment::MultiHeadMiniSplitConfig = serde_json::from_value(data.clone())
        .map_err(|err| {
            HaresError::Equipment(format!(
                "equipment '{display_name}': its effective Multi Head Mini Split payload is invalid: {err}"
            ))
        })?;
    if config.heads.len() != spec.head_zone_keys.len() {
        return Err(HaresError::Equipment(format!(
            "equipment '{display_name}': effective head count {} does not match head_zone_keys count {}",
            config.heads.len(),
            spec.head_zone_keys.len()
        )));
    }
    for (index, head) in config.heads.iter().enumerate() {
        if head.zone_key != spec.head_zone_keys[index] {
            return Err(HaresError::Equipment(format!(
                "equipment '{display_name}': effective head '{}' binds zone '{}' but head_zone_keys[{index}] is '{}'",
                head.head_id, head.zone_key, spec.head_zone_keys[index]
            )));
        }
    }
    Ok(())
}

/// Build the typed [`EquipmentConfig`] for a spec from its payload plus the
/// dwelling-level override layer and one ZIP sidecar value, validating the
/// merged payload against the typed struct the payload's type name
/// registers when the overrides landed something.
///
/// The layers, lowest first: the typed payload's own data, then the
/// dwelling-level override layers that reach this spec (in the canonical
/// vocabulary the payload's serde deserializer reads, applied by
/// [`apply_typed_overrides`]). A merged result that fails its schema is an error naming the
/// equipment and the offending field when serde's path tracking can see it
/// (the flattened heat-pump configs' members cannot be pathed; their
/// failures carry the deserialization problem alone), at the conversion
/// that applied the override; a payload no override touched is returned
/// unvalidated and is checked at init, whose rejection fails the build.
fn spec_config_from_typed(
    typed: &EquipmentConfig,
    spec: &hares_input::EquipmentSpec,
    base_zip: Option<hares_physics::zip::ZipLoad>,
    layers: hares_input::hpxml::OverrideLayers<'_>,
) -> Result<EquipmentConfig> {
    let ConfigPayload::Typed {
        type_name,
        version,
        data,
    } = &typed.payload
    else {
        // A spec carrying a non-typed EquipmentConfig is the raw channel;
        // the caller's raw branch handles it.
        return Err(HaresError::Equipment(format!(
            "equipment '{}': the spec's typed config does not carry a typed payload",
            spec.effective_instance_name()
        )));
    };
    let display_name = spec.effective_instance_name();
    let Value::Object(mut merged) = data.clone() else {
        return Err(HaresError::Equipment(format!(
            "equipment '{display_name}': its typed payload's data is not a JSON object and \
             cannot be override-merged"
        )));
    };
    let before_overrides = merged.clone();
    apply_typed_overrides(&mut merged, layers, type_name, display_name)?;
    // Validation rides the override delta: a value the schema rejects must
    // error at the merge that applied it, but a payload that carried its
    // defect before any override reached it keeps the init-time semantics
    // (the init fails the build): the merge changed nothing, so the merge
    // reports nothing.
    let overrides_landed = merged != before_overrides;
    // Peel the reserved "zip" override object (it travels inside the
    // override map) into the sidecar so deny_unknown_fields payloads never
    // see it; it is merged field-wise into the ZIP base.
    let zip_override = merged.remove("zip");
    let bus_override = merged.remove(RESERVED_ELECTRICAL_BUS_ID_OVERRIDE);
    let zip = merge_zip_override(
        base_zip,
        zip_override.as_ref(),
        &typed.ochre_class,
        display_name,
    )?;
    let merged_data = Value::Object(merged);
    if overrides_landed {
        hares_equipment::validate_typed_payload(type_name, &merged_data).map_err(|err| {
            HaresError::Equipment(format!(
                "equipment '{display_name}': its typed config rejected the merged \
                 parameters: {err}"
            ))
        })?;
    }
    validate_effective_multi_head_zone_keys(spec, type_name, &merged_data)?;
    let mut eq_cfg = EquipmentConfig::with_payload(
        display_name.to_string(),
        typed.ochre_class.clone(),
        ConfigPayload::Typed {
            type_name: type_name.clone(),
            version: *version,
            data: merged_data,
        },
    );
    eq_cfg.setpoints_reconciled = typed.setpoints_reconciled.clone();
    eq_cfg.hvac_controller = typed.hvac_controller;
    eq_cfg.zip = zip;
    eq_cfg.electrical_bus_id = resolve_electrical_bus_id(
        bus_override.as_ref(),
        spec.electrical_bus_id.or(Some(typed.electrical_bus_id)),
        display_name,
    )?;
    // The HPXML per-axis source-sequence rank travels in the sidecar so the
    // sequential-allocation planner can order a multi-system group.
    eq_cfg.hvac_sequence_rank = spec.hvac_sequence_rank;
    eq_cfg.hvac_cooling_sequence_rank = spec.hvac_cooling_sequence_rank;
    // The HPXML separate-backup marker travels with it so the planner can
    // exclude a backup from its zone's non-backup aggregate.
    eq_cfg.hvac_is_backup = spec.hvac_is_backup;
    // Source and distribution identities travel with the config so live
    // roster pairing can resolve shared blower airflow without the spec.
    eq_cfg.source_system_id = spec.system_id.clone();
    eq_cfg.distribution_system_idref = spec.distribution_system_idref.clone();
    Ok(eq_cfg)
}

/// Valid field names for the reserved `"zip"` override object, matching the
/// `ZipLoad` struct fields.
const ZIP_OVERRIDE_KEYS: &[&str] = &["zp", "ip", "pp", "zq", "iq", "pq", "pf", "v0"];

/// Merge a reserved `"zip"` override object field-wise over the effective
/// base ZIP for one equipment instance.
///
/// The base is, in precedence order: `base` (the spec's `zip_params` /
/// pre-existing sidecar), else the class-table defaults for `ochre_class`,
/// else `ZipLoad::constant_power()`. Partial overrides such as
/// `{"pf": 0.88}` replace only the named fields; all other fields are
/// inherited from the base. Returns `base` unchanged when there is no
/// override object.
///
/// A malformed override is a hard configuration error at dwelling build
/// time (matching the `deny_unknown_fields` ethos of typed configs): an
/// unknown key, a non-numeric value, or a non-object `"zip"` value all
/// fail loudly instead of being silently dropped.
fn merge_zip_override(
    base: Option<hares_physics::zip::ZipLoad>,
    zip_override: Option<&Value>,
    ochre_class: &str,
    equipment_name: &str,
) -> Result<Option<hares_physics::zip::ZipLoad>> {
    let obj = match zip_override {
        None => return Ok(base),
        Some(Value::Object(obj)) => obj,
        Some(other) => {
            return Err(HaresError::Equipment(format!(
                "equipment '{equipment_name}': \"zip\" override must be an object \
                 like {{\"pf\": 0.9}}, got: {other}"
            )));
        }
    };
    let mut zip = base
        .or_else(|| hares_physics::zip::zip_defaults_for_class(ochre_class))
        .unwrap_or_else(hares_physics::zip::ZipLoad::constant_power);
    for (key, value) in obj {
        let Some(v) = value.as_f64() else {
            return Err(HaresError::Equipment(format!(
                "equipment '{equipment_name}': non-numeric value for \"{key}\" in \
                 \"zip\" override: {value}"
            )));
        };
        match key.as_str() {
            "zp" => zip.zp = v,
            "ip" => zip.ip = v,
            "pp" => zip.pp = v,
            "zq" => zip.zq = v,
            "iq" => zip.iq = v,
            "pq" => zip.pq = v,
            "pf" => zip.pf = v,
            "v0" => zip.v0 = v,
            unknown => {
                return Err(HaresError::Equipment(format!(
                    "equipment '{equipment_name}': unknown field \"{unknown}\" in \
                     \"zip\" override; valid keys: {}",
                    ZIP_OVERRIDE_KEYS.join(", ")
                )));
            }
        }
    }
    // Magnitude bounds, not a point probe, at the override channel's
    // earliest stage: a cancelling row (e.g. zp = 1.79e308, ip = -1.79e308)
    // passes finiteness, the sum checks, and any single-voltage probe, but
    // NaNs real power across the service band, and an init that reads the
    // row fails the build for the same reason: the typo is rejected at the
    // earliest boundary that sees it. Shared bounds live in
    // `hares_physics::zip` (single source of truth with the init backstop).
    hares_physics::zip::validate_plausible_magnitudes(&zip).map_err(|err| {
        HaresError::Equipment(format!(
            "equipment '{equipment_name}': \"zip\" \
         override produced an implausible row: {err}"
        ))
    })?;
    Ok(Some(zip))
}

pub(crate) const HVAC_LOAD_FRACTION_KEYS: [&str; 3] = [
    "fraction_heating_load_served",
    "fraction_cooling_load_served",
    "fraction_load_served",
];

/// Whether a spec defers any capacity axis to autosizing.
pub(crate) fn defers_capacity_to_autosizing(spec: &hares_input::EquipmentSpec) -> bool {
    ["autosize_heating", "autosize_cooling", "autosize_backup"]
        .iter()
        .any(|key| spec.parameters.get(*key).and_then(Value::as_bool) == Some(true))
}

/// Supply the typed schema an autosized spec's fraction overrides are checked
/// against. A pending spec has no typed payload yet, so the registry's valid
/// sample supplies only the schema check; none of its values enter the spec.
fn autosize_fraction_override_schema(
    spec: &hares_input::EquipmentSpec,
) -> Result<(String, Map<String, Value>)> {
    let config = spec
        .typed_config
        .clone()
        .or_else(|| hares_equipment::sample_config::sample_config_for_class(&spec.name))
        .ok_or_else(|| {
            HaresError::Equipment(format!(
                "equipment '{}': no typed config schema is registered for autosizing",
                spec.effective_instance_name()
            ))
        })?;
    let ConfigPayload::Typed {
        type_name,
        data: Value::Object(data),
        ..
    } = config.payload
    else {
        return Err(HaresError::Equipment(format!(
            "equipment '{}': autosizing requires a typed config schema",
            spec.effective_instance_name()
        )));
    };
    Ok((type_name, data))
}

/// Land the effective load-fraction overrides on specs whose capacities are
/// deferred to autosizing. The ordinary equipment merge runs after autosizing,
/// but the sized nameplate must already reflect the same fraction the runtime
/// roster will read. Wildcards follow the typed schema, class and instance
/// layers retain their ordinary precedence, and Ideal HVAC keeps its single
/// heating-first fraction control on both sizing axes.
pub(crate) fn apply_hvac_load_fraction_overrides_for_autosize(
    specs: &mut [hares_input::EquipmentSpec],
    overrides: &Value,
) -> Result<()> {
    let Value::Object(root) = overrides else {
        return Err(non_object_overrides(overrides));
    };
    for spec in specs {
        if !defers_capacity_to_autosizing(spec)
            || hares_input::hpxml::is_multi_head_mini_split(&spec.name)
        {
            continue;
        }
        let layers = hares_input::hpxml::override_layers_for_spec(root, spec)?;
        let has_fraction_override = layers.all_ascending().any(|(_, layer)| {
            HVAC_LOAD_FRACTION_KEYS
                .iter()
                .any(|key| layer.contains_key(*key))
        });
        if has_fraction_override {
            let (type_name, schema) = autosize_fraction_override_schema(spec)?;
            if let Some((_, wildcard)) = layers.wildcard {
                for key in HVAC_LOAD_FRACTION_KEYS {
                    if let Some(value) = wildcard.get(key)
                        && typed_reads(
                            &type_name,
                            &schema,
                            key,
                            value,
                            spec.effective_instance_name(),
                        )?
                    {
                        spec.parameters.insert(key.to_string(), value.clone());
                    }
                }
            }
            for (_, layer) in layers.targeted() {
                for key in HVAC_LOAD_FRACTION_KEYS {
                    if let Some(value) = layer.get(key) {
                        spec.parameters.insert(key.to_string(), value.clone());
                    }
                }
            }
        }

        if spec.name == "Ideal HVAC" {
            let equipment = spec.effective_instance_name().to_string();
            remove_override_shadowed_ideal_fractions(
                &mut spec.parameters,
                layers,
                "Ideal HVAC",
                &equipment,
            );
            // A differing pair is an ambiguous declaration, not a value to
            // normalize away. Reject it before sizing; the rebuild preserves
            // the axis declarations for the equipment's own validation too.
            let heating = spec
                .parameters
                .get("fraction_heating_load_served")
                .and_then(Value::as_f64);
            let cooling = spec
                .parameters
                .get("fraction_cooling_load_served")
                .and_then(Value::as_f64);
            if let (Some(heating), Some(cooling)) = (heating, cooling)
                && heating != cooling
            {
                return Err(HaresError::Equipment(format!(
                    "equipment '{equipment}': fraction_heating_load_served ({heating}) and \
                     fraction_cooling_load_served ({cooling}) differ; Ideal HVAC serves both \
                     modes with one declared fraction"
                )));
            }
            let effective = HVAC_LOAD_FRACTION_KEYS
                .iter()
                .find_map(|key| spec.parameters.get(*key).and_then(Value::as_f64));
            if let Some(fraction) = effective {
                for key in HVAC_LOAD_FRACTION_KEYS {
                    spec.parameters
                        .insert(key.to_string(), Value::from(fraction));
                }
            }
        }
    }
    Ok(())
}

/// The config of `spec` with the dwelling's equipment overrides applied:
/// the wildcard's parameters the equipment reads, then its class entry,
/// then its instance-qualified entry.
///
/// # Errors
///
/// A malformed override map ([`hares_input::hpxml::override_layers_for_spec`]), the
/// reserved `equipment_id` in a layer, a parameter the equipment cannot take
/// (a typed config's schema or a load's parameter list rejects it), or a
/// malformed `zip` override.
pub(crate) fn merged_equipment_config(
    spec: &hares_input::EquipmentSpec,
    overrides: &Value,
) -> Result<EquipmentConfig> {
    let Value::Object(root) = overrides else {
        return Err(non_object_overrides(overrides));
    };
    let layers = hares_input::hpxml::override_layers_for_spec(root, spec)?;
    let display_name = spec.effective_instance_name();
    // Every key the override merge receives is checked against the
    // removed-keys table before anything merges, the wildcard ("all"/"*")
    // payload included: the raw path accepts any key, so without the walk
    // an old key would be silently ignored, and a typed payload's own
    // unknown-key error names no replacement. The class key drives the
    // config-type lookup; the display name and source key drive the
    // message.
    for (source, layer) in layers.all_ascending() {
        check_layer_removed_keys(&spec.name, display_name, source, layer)?;
    }
    if let Some(typed) = &spec.typed_config
        && matches!(typed.payload, ConfigPayload::Typed { .. })
    {
        return spec_config_from_typed(typed, spec, spec.zip_params.or(typed.zip), layers);
    }

    let mut merged = raw_load_parameters(spec, layers)?;
    remove_override_shadowed_setpoint_sources(&mut merged, layers, display_name);
    // Raw equipment honor the reserved "zip" override object too, for
    // consistency with typed equipment: it is merged field-wise over the
    // spec's zip_params base and folded back into `zip_params`, which
    // `equipment_config_from_spec` stores in the sidecar (the only ZIP
    // channel).
    let zip_override = merged.remove("zip");
    let bus_override = merged.remove(RESERVED_ELECTRICAL_BUS_ID_OVERRIDE);
    let zip_params = merge_zip_override(
        spec.zip_params,
        zip_override.as_ref(),
        &spec.name,
        display_name,
    )?;
    let merged_spec = hares_input::EquipmentSpec {
        instance_name: spec.instance_name.clone(),
        name: spec.name.clone(),
        fuel_type: spec.fuel_type,
        parameters: merged,
        typed_overrides: spec.typed_overrides.clone(),
        zip_params,
        typed_config: spec.typed_config.clone(),
        system_id: spec.system_id.clone(),
        zone_key: spec.zone_key.clone(),
        head_zone_keys: spec.head_zone_keys.clone(),
        distribution_system_idref: spec.distribution_system_idref.clone(),
        related_hvac_idref: spec.related_hvac_idref.clone(),
        primary_role: spec.primary_role.clone(),
        heating_setpoint_source: spec.heating_setpoint_source.clone(),
        cooling_setpoint_source: spec.cooling_setpoint_source.clone(),
        electrical_bus_id: Some(resolve_electrical_bus_id(
            bus_override.as_ref(),
            spec.electrical_bus_id,
            display_name,
        )?),
        hvac_sequence_rank: spec.hvac_sequence_rank,
        hvac_cooling_sequence_rank: spec.hvac_cooling_sequence_rank,
        hvac_is_backup: spec.hvac_is_backup,
    };
    equipment_config_from_spec(&merged_spec)
}

/// The reserved override object that carries an equipment's ZIP
/// coefficients, which every equipment takes.
const RESERVED_ZIP_OVERRIDE: &str = "zip";

/// The reserved override key that carries an equipment's electrical bus id.
/// Like `zip` it travels inside the override map and is peeled into the
/// [`EquipmentConfig`] sidecar so `deny_unknown_fields` payloads never see
/// it.
const RESERVED_ELECTRICAL_BUS_ID_OVERRIDE: &str = "electrical_bus_id";

/// Resolve an equipment's electrical bus id from the reserved
/// `"electrical_bus_id"` override value (which wins) and the spec's own
/// field. A malformed override (non-integer, negative, or beyond `u16`) is
/// a hard configuration error at build time, matching the reserved `zip`
/// object's ethos.
fn resolve_electrical_bus_id(
    override_value: Option<&Value>,
    spec_value: Option<hares_types::BusId>,
    equipment_name: &str,
) -> Result<hares_types::BusId> {
    let Some(value) = override_value else {
        return Ok(spec_value.unwrap_or(hares_types::BusId::MAIN));
    };
    // Accept any finite integral number in range (so `1.0` from a TOML/JSON
    // producer lands like `1`), matching the equipment-id parser's style.
    let Some(id) = value.as_f64() else {
        return Err(HaresError::Equipment(format!(
            "equipment '{equipment_name}': \"electrical_bus_id\" must be a \
             non-negative integer bus id, got: {value}"
        )));
    };
    if !id.is_finite() || id < 0.0 || id.fract() != 0.0 || id > u16::MAX as f64 {
        return Err(HaresError::Equipment(format!(
            "equipment '{equipment_name}': invalid electrical_bus_id value {id}: \
             must be a non-negative integer within u16 range"
        )));
    }
    Ok(hares_types::BusId(id as u16))
}

/// The removed-key check one override layer's keys run through: the key
/// is looked up under the class's config type (the same class-to-config
/// mapping the registry's factories implement) and an old key fails
/// naming its replacement. Payload fields (`bms_mode`, `charging_strategy`)
/// have their JSON-string variant keys pathed under the variant (and
/// `bms_mode` typed JSON objects are walked the same way); an array
/// field's element objects are walked under the `[]` row.
fn check_override_removed_key(
    class: &str,
    display_name: &str,
    source: &str,
    key: &str,
    value: &Value,
) -> Result<()> {
    let Some(config_type) = hares_equipment::config_type_for_class(class) else {
        return Ok(());
    };
    let reject = |row_key: String| -> Result<()> {
        if let Some(replacement) =
            hares_input::removed_key(hares_input::KeyScope::EquipmentConfig, &row_key)
        {
            return Err(HaresError::Dwelling(format!(
                "equipment '{display_name}' ({source}): configuration key '{row_key}' \
                 was removed: {replacement}"
            )));
        }
        Ok(())
    };
    reject(format!("{config_type}.{key}"))?;
    // Walk variant keys inside payload fields: `bms_mode` accepts either a
    // JSON string or a typed JSON object; `charging_strategy` carries a
    // JSON-string payload (an object value is rejected later by typed
    // deserialization, and walking it here still reports any removed key).
    if key == "bms_mode" || key == "charging_strategy" {
        let payload = match value {
            Value::String(text) => serde_json::from_str::<Value>(text).ok(),
            object @ Value::Object(_) => Some(object.clone()),
            _ => None,
        };
        if let Some(Value::Object(variants)) = payload {
            for (variant, fields) in &variants {
                if let Value::Object(map) = fields {
                    for field in map.keys() {
                        reject(format!("{config_type}.{key}.{variant}.{field}"))?;
                    }
                }
            }
        }
    }
    // The array rows: every element object's keys against the `[]` row.
    if let Some(items) = value.as_array() {
        for item in items {
            if let serde_json::Value::Object(map) = item {
                for field in map.keys() {
                    reject(format!("{config_type}.{key}[].{field}"))?;
                }
            }
        }
    }
    Ok(())
}

/// The layer walk: every key of the layer's payload, the value beside it.
fn check_layer_removed_keys(
    class: &str,
    display_name: &str,
    source: &str,
    layer: &Map<String, Value>,
) -> Result<()> {
    for (key, value) in layer {
        check_override_removed_key(class, display_name, source, key, value)?;
    }
    Ok(())
}

/// The reserved `envelope` override, deserialised and validated: the
/// scales the boundary construction multiplies its selected layers by, the
/// Kiva soil capacity mode, and the optional numeric soil capacity override.
/// Absent from the map (the setting `None` or the key absent), the unit scale
/// default and the `physical_hpxml` mode. A malformed object (a non-object
/// value, a field the struct does not declare), an out-of-bounds or invalid
/// field, or an `energyplus_parity` mode combined with a numeric capacity in
/// the override is an error naming the key and the field, at the assembly
/// boundary before any side effect.
///
/// # Errors
///
/// [`HaresError::Dwelling`] naming the key and the offending field when the
/// object does not deserialise, its fields are out of bounds or invalid, or
/// the parity mode conflicts with a numeric capacity override.
pub(crate) fn extract_envelope_scales(overrides: Option<&Value>) -> Result<EnvelopeScales> {
    let Some(value) = overrides.and_then(|root| root.get(hares_input::ENVELOPE_OVERRIDE_KEY))
    else {
        return Ok(EnvelopeScales::default());
    };
    let scales: EnvelopeScales = serde_json::from_value(value.clone()).map_err(|err| {
        HaresError::Dwelling(format!(
            "the '{}' override rejected: {err}",
            hares_input::ENVELOPE_OVERRIDE_KEY
        ))
    })?;
    scales
        .validate()
        .map_err(|err| HaresError::Dwelling(err.to_string()))?;
    Ok(scales)
}

/// The reserved `natural_ventilation` override, deserialised, resolved and
/// validated: the operable-window control policy the assembly builds the
/// solver's apertures and policy from. Absent (the setting `None` or the key
/// absent), `None`: the assembled default `AutomaticComfort` policy. A
/// malformed object, an out-of-bounds field, a stateful schedule or a mode
/// that reads an unsupported field is an error naming the key and the field,
/// at the assembly boundary before any side effect.
///
/// # Errors
///
/// [`HaresError::Dwelling`] naming the key and the offending field when the
/// object does not deserialise or does not resolve.
pub(crate) fn extract_natural_ventilation_control(
    overrides: Option<&Value>,
) -> Result<Option<hares_input::NaturalVentilationControlConfig>> {
    let Some(value) =
        overrides.and_then(|root| root.get(hares_input::NATURAL_VENTILATION_OVERRIDE_KEY))
    else {
        return Ok(None);
    };
    let raw: hares_input::NaturalVentilationOverride = serde_json::from_value(value.clone())
        .map_err(|err| {
            HaresError::Dwelling(format!(
                "the '{}' override rejected: {err}",
                hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
            ))
        })?;
    raw.resolve().map(Some)
}

/// Apply the envelope scales to the boundary inputs, after the row
/// selection: the resistance scale multiplies every opaque layer's
/// resistance and the thermal-mass scale every such layer's capacitance,
/// on the LUT row's layers, the input's own material layers, and the
/// single-resistor fallback the no-layer path builds from, and also scales
/// the material path's `exterior_extra_r_m2_k_w` addition. The films are
/// unscaled and the Kiva-coupled slab and below-grade foundation wall models
/// and the fenestration are outside both scales: the ground models own their
/// soil resistance, and a window's resistance is its U-factor decomposition's.
pub(crate) fn apply_envelope_scales(
    building: &Building,
    inputs: &mut [hares_envelope::BoundaryInput],
    scales: &EnvelopeScales,
) {
    use hares_input::hpxml::BoundaryType;
    for (bd, input) in building.boundaries.iter().zip(inputs.iter_mut()) {
        if matches!(
            bd.boundary_type,
            BoundaryType::Slab | BoundaryType::Window | BoundaryType::Skylight
        ) {
            continue;
        }
        // A below-grade ground-coupled foundation wall couples to the Kiva 2D
        // ground domain, so scaling its real layers would corrupt the ground
        // physics. Its above-grade outdoor sibling holds only real building
        // material layers and scales normally.
        if bd.boundary_type == BoundaryType::FoundationWall && bd.exterior == ZoneRef::Ground {
            continue;
        }
        for layer in &mut input.precomputed_rc {
            layer.resistance_m2_k_w *= scales.opaque_r_scale;
            layer.capacitance_kj_m2_k *= scales.thermal_mass_scale;
        }
        for layer in &mut input.material_layers {
            // The layer's resistance is its thickness over its conductivity
            // and its capacitance its density by specific heat by thickness:
            // scaling the conductivity's inverse scales the resistance alone,
            // scaling the density the capacitance alone.
            layer.conductivity_w_m_k /= scales.opaque_r_scale;
            layer.density_kg_m3 *= scales.thermal_mass_scale;
        }
        input.fallback_r_m2_k_w *= scales.opaque_r_scale;
        input.exterior_extra_r_m2_k_w *= scales.opaque_r_scale;
    }
}

/// The typed-config type name of the stationary battery.
const BATTERY_TYPE_NAME: &str = "Battery";

/// Every stationary battery's control must be declared where the dwelling
/// is assembled: HPXML has no battery-control element, and OCHRE resolves a
/// battery's control per step from a control signal or its schedule
/// (Equipment/Generator.py:27, Equipment/Battery.py:205), never from
/// HPXML. A battery resolved with no `bms_mode` would otherwise take the
/// `Manual` default silently, seed no management actor, and idle for the
/// whole run while looking configured. The override map is the one route a
/// declared control has into assembly (a `BatteryManagement` actor joins a
/// built dwelling and drives the battery from outside the input), so a
/// battery whose merged config still carries no `bms_mode` fails here,
/// named with its input.
///
/// Runs before any equipment is constructed so the build fails before side
/// effects, not partway through the population.
pub(crate) fn validate_battery_controls(
    specs: &[hares_input::EquipmentSpec],
    overrides: &Value,
    hpxml_display: &str,
) -> Result<()> {
    for spec in specs {
        let Some(typed) = &spec.typed_config else {
            continue;
        };
        let ConfigPayload::Typed { type_name, .. } = &typed.payload else {
            continue;
        };
        if type_name != BATTERY_TYPE_NAME {
            continue;
        }
        let merged = merged_equipment_config(spec, overrides)?;
        let display = spec.effective_instance_name().to_string();
        let system = spec.system_id.as_deref().unwrap_or("unknown");
        let battery: hares_equipment::BatteryConfig = merged.typed().map_err(|err| {
            HaresError::Equipment(format!(
                "battery '{display}' (SystemIdentifier '{system}', input '{}'): \
                 its typed config cannot be read: {err}",
                hpxml_display
            ))
        })?;
        let context =
            format!("battery '{display}' (SystemIdentifier '{system}', input '{hpxml_display}')");
        // The merged configuration is validated before any equipment is
        // constructed, so an invalid field (including `bms_mode` or
        // `grid_export_rule`) fails the build with the battery's identity,
        // not an anonymous init-time failure.
        battery.validate().map_err(|err| {
            HaresError::Equipment(format!(
                "{context}: its merged configuration is invalid: {err}"
            ))
        })?;
        if battery.bypass_mode {
            // `BatteryConfig::validate` admits only absent or Manual control,
            // here and on direct or dynamic equipment initialization.
            continue;
        }
        if battery.bms_mode.is_some() {
            continue;
        }
        return Err(HaresError::Equipment(format!(
            "{context}: no control is declared for it and HPXML has none to \
             resolve; built as is, the battery takes the `Manual` default, \
             seeds no management actor and idles for the whole run. Declare \
             `bms_mode` on the battery's override (a bare \"Manual\" follows \
             commands; a typed mode object like {{\"SelfConsumption\": \
             {{\"min_soc\": 0.1, \"max_soc\": 1.0, \"solar_only_charging\": \
             false, \"surplus_deadband_w\": 0.0}}}} configures a policy), or \
             build the dwelling first, then add the battery with \
             `Dwelling::add_equipment` and drive it with a \
             `BatteryManagement` actor attached via `Dwelling::add_actor`"
        )));
    }
    Ok(())
}

fn non_object_overrides(overrides: &Value) -> HaresError {
    HaresError::Equipment(format!(
        "equipment overrides payload must be a JSON object mapping \
         equipment names to override fields, got: {overrides}; a \
         non-object payload can never match an equipment name and \
         would silently no-op every override"
    ))
}

/// Rejects the reserved `equipment_id` in the override layer `source`:
/// equipment ids are assigned by the dwelling.
fn reject_reserved_key(source: &str, key: &str, equipment: &str) -> Result<()> {
    if key == hares_equipment::config::KEY_EQUIPMENT_ID {
        return Err(HaresError::InvalidEquipmentParameter {
            equipment: equipment.to_string(),
            key: key.to_string(),
            reason: format!(
                "in the '{source}' override is rejected: equipment ids are \
                 assigned by the dwelling, not configurable; remove the field"
            ),
        });
    }
    Ok(())
}

/// The value a load's parameter `key` has once the override layers that
/// reach it are applied: the highest-precedence layer that names it, else
/// its resolved value.
fn layered_value<'v>(
    resolved: &'v Map<String, Value>,
    layers: hares_input::hpxml::OverrideLayers<'v>,
    key: &str,
) -> Option<&'v Value> {
    override_layer_value(layers, key).or_else(|| resolved.get(key))
}

/// Whether the typed config `type_name` with payload `data` has the field
/// `key` (given `value`).
fn typed_reads(
    type_name: &str,
    data: &Map<String, Value>,
    key: &str,
    value: &Value,
    equipment: &str,
) -> Result<bool> {
    // Reserved sidecars share the override map with typed fields but are
    // peeled before typed validation. Ignore them in this schema check too:
    // once a wildcard sidecar has landed, its unknown-field error otherwise
    // looks like evidence that an unrelated key is readable.
    let mut sanitized;
    let data = if data.contains_key(RESERVED_ZIP_OVERRIDE)
        || data.contains_key(RESERVED_ELECTRICAL_BUS_ID_OVERRIDE)
    {
        sanitized = data.clone();
        sanitized.remove(RESERVED_ZIP_OVERRIDE);
        sanitized.remove(RESERVED_ELECTRICAL_BUS_ID_OVERRIDE);
        &sanitized
    } else {
        data
    };
    hares_equipment::typed_payload_reads(type_name, data, key, value)
        .map_err(|err| HaresError::Equipment(format!("equipment '{equipment}': {err}")))
}

/// Whether the equipment `spec` reads the wildcard parameter `key` (given
/// `value`) once the override layers of `root` that reach it are applied: a
/// typed config whose schema has the field, or a raw-parameter load whose
/// list holds it. A raw spec of a class no list declares vouches for no
/// parameter.
fn spec_reads(
    spec: &hares_input::EquipmentSpec,
    root: &Map<String, Value>,
    key: &str,
    value: &Value,
) -> Result<bool> {
    if let Some(EquipmentConfig {
        payload: ConfigPayload::Typed {
            type_name, data, ..
        },
        ..
    }) = &spec.typed_config
    {
        return match data.as_object() {
            Some(data) => typed_reads(type_name, data, key, value, spec.effective_instance_name()),
            None => Ok(false),
        };
    }
    let Some(params) = hares_equipment::raw_params_for_class(&spec.name) else {
        return Ok(false);
    };
    let layers = hares_input::hpxml::override_layers_for_spec(root, spec)?;
    Ok(params.reads(key, &|name| layered_value(&spec.parameters, layers, name)))
}

/// Checks the wildcard override (`all` or `*`) against the whole
/// population: every parameter it gives is read by some equipment of the
/// dwelling. Each equipment then takes the wildcard parameters it reads and
/// skips the rest, which other equipment read.
///
/// # Errors
///
/// Both wildcard spellings, a wildcard that is not an object, the reserved
/// `equipment_id`, a fraction under both of its spellings, or a parameter no
/// equipment reads (a misspelling).
pub(crate) fn validate_wildcard_override(
    overrides: &Value,
    population: &[&hares_input::EquipmentSpec],
) -> Result<()> {
    let Value::Object(root) = overrides else {
        return Err(non_object_overrides(overrides));
    };
    let Some((source, wildcard)) = hares_input::hpxml::wildcard_override(root)? else {
        return Ok(());
    };
    let every_equipment = format!("every equipment (the '{source}' override)");
    hares_equipment::check_one_gain_spelling(wildcard, &every_equipment)?;
    for (key, value) in wildcard {
        reject_reserved_key(source, key, &every_equipment)?;
        let key = hares_equipment::canonical_gain_key(key);
        if key == RESERVED_ZIP_OVERRIDE || key == RESERVED_ELECTRICAL_BUS_ID_OVERRIDE {
            continue;
        }
        let mut read = false;
        for spec in population {
            if spec_reads(spec, root, key, value)? {
                read = true;
                break;
            }
        }
        if read {
            continue;
        }
        return Err(HaresError::InvalidEquipmentParameter {
            equipment: every_equipment,
            key: key.to_string(),
            reason: format!("in the '{source}' override is read by no equipment of this dwelling"),
        });
    }
    Ok(())
}

/// The parameters of a raw-parameter load with the overrides that reach it
/// applied: the wildcard's parameters the load reads once every layer is
/// applied (the rest are other equipment's, checked by
/// [`validate_wildcard_override`]), then its class and instance entries in
/// ascending order, each HPXML gain spelling rewritten to the parameter it
/// stands for so that it replaces the resolved value.
///
/// # Errors
///
/// The reserved `equipment_id`; a fraction under both spellings in one
/// layer; a parameter of a targeted layer the load does not read (named in
/// the error with the list it reads and the layer's source). A raw spec of a
/// class no list declares takes the whole wildcard and its targeted entries
/// unchecked, and vouches for no
/// wildcard parameter.
fn raw_load_parameters(
    spec: &hares_input::EquipmentSpec,
    layers: hares_input::hpxml::OverrideLayers<'_>,
) -> Result<Map<String, Value>> {
    use hares_equipment::canonical_gain_key;
    use hares_input::hpxml::nested_insert;

    let params = hares_equipment::raw_params_for_class(&spec.name);
    let display_name = spec.effective_instance_name();
    let mut merged = spec.parameters.clone();
    hares_equipment::canonicalize_gain_params(&mut merged, &spec.name)?;
    if let Some((source, wildcard)) = layers.wildcard {
        hares_equipment::check_one_gain_spelling(wildcard, display_name)?;
        let lookup = |name: &str| layered_value(&spec.parameters, layers, name);
        for (key, value) in wildcard {
            reject_reserved_key(source, key, display_name)?;
            let key = canonical_gain_key(key);
            if key == RESERVED_ZIP_OVERRIDE
                || key == RESERVED_ELECTRICAL_BUS_ID_OVERRIDE
                || params.is_none_or(|params| params.reads(key, &lookup))
            {
                nested_insert(&mut merged, key, value);
            }
        }
    }
    // The class entry and the instance-qualified entry apply in ascending
    // order, so an instance value is the last word on its key. Every
    // targeted layer is validated against the merged result, so a numbered
    // parameter (`phase_4_power_w`) composes with a `phase_len` a different
    // layer set, in either direction.
    for (source, layer) in layers.targeted() {
        hares_equipment::check_one_gain_spelling(layer, display_name)?;
        for (key, value) in layer {
            reject_reserved_key(source, key, display_name)?;
            nested_insert(&mut merged, canonical_gain_key(key), value);
        }
    }
    if let Some(params) = params {
        for (source, layer) in layers.targeted() {
            if let Some(key) = layer.keys().map(|key| canonical_gain_key(key)).find(|key| {
                *key != RESERVED_ZIP_OVERRIDE
                    && *key != RESERVED_ELECTRICAL_BUS_ID_OVERRIDE
                    && !params.reads(key, &|name| merged.get(name))
            }) {
                return Err(HaresError::InvalidEquipmentParameter {
                    equipment: display_name.to_string(),
                    key: key.to_string(),
                    reason: format!(
                        "in the '{source}' override is not a parameter a {} reads; it reads: {}",
                        params.kind,
                        params.describe()
                    ),
                });
            }
        }
    }
    Ok(merged)
}

/// Applies the overrides that reach a typed config to its payload: the
/// wildcard's parameters its schema has (the rest are other equipment's,
/// checked by [`validate_wildcard_override`]), then its class and
/// instance-qualified entries in ascending order, which the schema
/// validates after the merge.
fn apply_typed_overrides(
    merged: &mut Map<String, Value>,
    layers: hares_input::hpxml::OverrideLayers<'_>,
    type_name: &str,
    equipment: &str,
) -> Result<()> {
    use hares_input::hpxml::nested_insert;

    if let Some((source, wildcard)) = layers.wildcard {
        for (key, value) in wildcard {
            reject_reserved_key(source, key, equipment)?;
            reject_shadowed_wh_efficiency(type_name, merged, layers, key, value, equipment)?;
            reject_shadowed_stage_scalar(type_name, merged, layers, key, value, equipment)?;
            if key == RESERVED_ZIP_OVERRIDE
                || key == RESERVED_ELECTRICAL_BUS_ID_OVERRIDE
                || typed_reads(type_name, merged, key, value, equipment)?
            {
                nested_insert(merged, key, value);
                if key == SETPOINT_OBJECT_KEY {
                    replace_named_setpoint_sources(merged, value);
                }
            }
        }
    }
    for (source, layer) in layers.targeted() {
        for (key, value) in layer {
            reject_reserved_key(source, key, equipment)?;
            reject_shadowed_wh_efficiency(type_name, merged, layers, key, value, equipment)?;
            reject_shadowed_stage_scalar(type_name, merged, layers, key, value, equipment)?;
            nested_insert(merged, key, value);
            if key == SETPOINT_OBJECT_KEY {
                replace_named_setpoint_sources(merged, value);
            }
        }
    }
    remove_override_shadowed_ideal_fractions(merged, layers, type_name, equipment);
    remove_override_shadowed_setpoint_sources(merged, layers, equipment);
    Ok(())
}

/// The value a key's override layers give it, by the merge's layer
/// order (highest precedence first): the instance entry when it names the
/// key, else the class entry, else the wildcard. `None` when no layer names
/// it. A layer that names the key with a `null` returns that null: the
/// merge applies the higher layer last, so a null is the last word on the
/// key (an unset), not a fall-through to the layer beneath.
fn override_layer_value<'a>(
    layers: hares_input::hpxml::OverrideLayers<'a>,
    key: &str,
) -> Option<&'a Value> {
    layers
        .all_descending()
        .find_map(|(_, layer)| layer.get(key))
}

/// The ideal HVAC's fraction fields are two channels for ONE load-fraction
/// control its init reads the heating field ahead of, so an override of one
/// field could never apply while the resolution's value stood in the other.
/// When the override layers set exactly one of the pair, the merge removes
/// the other, making the overridden field the tier the init reads (the same
/// shadow removal a constant setpoint's override applies to its schedule
/// source). The layers naming both fields remove neither: the init refuses
/// the differing pair that remains, naming both. A `null` names no value
/// (the merge's own unset), so it sets neither field and removes neither:
/// the resolution's value on the surviving channel stands.
fn remove_override_shadowed_ideal_fractions(
    merged: &mut Map<String, Value>,
    layers: hares_input::hpxml::OverrideLayers<'_>,
    type_name: &str,
    equipment: &str,
) {
    if type_name != "Ideal HVAC" {
        return;
    }
    let set = |key: &str| override_layer_value(layers, key).is_some_and(|value| !value.is_null());
    let heating_set = set("fraction_heating_load_served");
    let cooling_set = set("fraction_cooling_load_served");
    let removed = match (heating_set, cooling_set) {
        (true, false) => "fraction_cooling_load_served",
        (false, true) => "fraction_heating_load_served",
        _ => return,
    };
    if merged.remove(removed).is_some() {
        tracing::debug!(
            equipment,
            removed_field = removed,
            "an override of the ideal HVAC's other fraction field replaces \
             the resolution's value on the load-fraction control"
        );
    }
}

/// The `setpoint` block's sides and the config key each side's schedule
/// source is read from: the thermostat reads the source ahead of the
/// constant setpoint (`hvac_core.rs` init's "Build setpoint sources: CSV
/// column > daily profile > constant"), so a constant setpoint an override
/// layer sets could never apply while the resolution's source stood. The
/// merge removes the matching source when the override sets the constant,
/// making the override the tier the engine reads.
const SETPOINT_SOURCE_SHADOWS: [(&str, &str); 2] = [
    ("heating", "heating_setpoint_source"),
    ("cooling", "cooling_setpoint_source"),
];

/// The setpoint block's key inside a typed payload. The per-side sources and
/// constants live under it, so the merge reaches them through this key.
const SETPOINT_OBJECT_KEY: &str = "setpoint";

/// A setpoint source is a tagged value, not a struct to field-merge: an
/// override that names one replaces it whole. Without this, a `column_ref`
/// override over a `daily_profile` base deep-merges into a hybrid carrying
/// the profile's fields as unknown keys, which the source's
/// `deny_unknown_fields` rejects; replacing keeps a variant change a clean,
/// valid override.
///
/// When an override replaces a side's source with a non-null source and does
/// not explicitly supply `{side}_setpoint_c` in the same override, any
/// resolver-seeded companion constant on that side is cleared so
/// `HvacEquipment::init` does not treat the stale constant as a user-named
/// deadband axis.
fn replace_named_setpoint_sources(merged: &mut Map<String, Value>, override_setpoint: &Value) {
    let Some(overrides) = override_setpoint.as_object() else {
        return;
    };
    let Some(merged_sp) = merged
        .get_mut(SETPOINT_OBJECT_KEY)
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for (prefix, source_key) in SETPOINT_SOURCE_SHADOWS {
        if let Some(source) = overrides.get(source_key) {
            merged_sp.insert(source_key.to_string(), source.clone());
            let constant_key = format!("{prefix}_setpoint_c");
            if !source.is_null() && !overrides.contains_key(&constant_key) {
                merged_sp.remove(&constant_key);
            }
        }
    }
}

/// The constant setpoint, in Celsius, that the override layers set on one
/// thermostat side, when they set one. The layers are walked highest
/// precedence first (instance, class, wildcard), so a higher layer's entry
/// is the last word on the key: a `null` there unsets the constant and does
/// not re-expose the layer beneath. A layer that sets a non-null
/// `{prefix}_setpoint_source` without a same-layer constant supersedes the
/// lower layers' constants: the walk returns `None` rather than descending
/// into a constant the new source replaces. A non-numeric value fails the
/// merged payload's schema at the validation that follows the merge.
pub(crate) fn override_constant_setpoint_value(
    layers: hares_input::hpxml::OverrideLayers<'_>,
    prefix: &str,
) -> Option<f64> {
    let constant_key = format!("{prefix}_setpoint_c");
    let source_key = format!("{prefix}_setpoint_source");
    for (_, layer) in layers.all_descending() {
        let Some(sp) = layer.get(SETPOINT_OBJECT_KEY).and_then(Value::as_object) else {
            continue;
        };
        if let Some(value) = sp.get(&constant_key) {
            return value.as_f64();
        }
        if sp.get(&source_key).is_some_and(|value| !value.is_null()) {
            return None;
        }
    }
    None
}

/// Remove the merged config's per-side schedule sources that a constant
/// setpoint the override layer set shadows, logging each replacement at
/// debug. Runs after the override layers land, so the constant the layer
/// set is the tier the engine's setpoint chain reads.
fn remove_override_shadowed_setpoint_sources(
    merged: &mut Map<String, Value>,
    layers: hares_input::hpxml::OverrideLayers<'_>,
    equipment: &str,
) {
    let Some(sp_obj) = merged
        .get_mut(SETPOINT_OBJECT_KEY)
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for (prefix, source_key) in SETPOINT_SOURCE_SHADOWS {
        if override_constant_setpoint_value(layers, prefix).is_some()
            && sp_obj.remove(source_key).is_some()
        {
            tracing::debug!(
                equipment,
                side = prefix,
                removed_source = source_key,
                "a constant setpoint override replaces the schedule source"
            );
        }
    }
}

/// The coldest and warmest value a surviving schedule source can read,
/// when its year of values is knowable from the config alone: a
/// constant's own value; a daily profile's or a solar-aware profile's
/// extremes over its fractions, monthly multipliers and maximum (the
/// product `value_at` evaluates). `None` for the kinds whose values the
/// runtime reads from data the config does not carry (a schedule-file
/// column and the time windows), which the runtime's cross-tier check
/// catches instead.
fn schedule_source_extremes(source: &hares_types::ScheduleSourceConfig) -> Option<(f64, f64)> {
    use hares_types::ScheduleSourceConfig as S;
    fn extremes<'a>(
        fractions: impl Iterator<Item = &'a f64>,
        multipliers: &'a [f64],
        max_value: f64,
    ) -> Option<(f64, f64)> {
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        for fraction in fractions {
            for multiplier in multipliers {
                let value = fraction * multiplier * max_value;
                min = min.min(value);
                max = max.max(value);
            }
        }
        Some((min, max))
    }
    match source {
        S::Constant(value) => Some((*value, *value)),
        S::DailyProfile {
            weekday,
            weekend,
            month_multipliers,
            max_value,
        } => extremes(
            weekday.iter().chain(weekend.iter()),
            month_multipliers,
            *max_value,
        ),
        S::SolarAware {
            daytime_fraction,
            evening_fraction,
            overnight_fraction,
            month_multipliers,
            max_value,
            ..
        } => extremes(
            [*daytime_fraction, *evening_fraction, *overnight_fraction].iter(),
            month_multipliers,
            *max_value,
        ),
        S::ColumnRef { .. } | S::TimeWindows { .. } => None,
    }
}

/// The cross-tier deadband warnings a merged config's setpoint block
/// carries: a constant setpoint (an override layer's among them) named on
/// one side against the surviving schedule source on the other, whose
/// knowable coldest or warmest step crosses the constant. The init's
/// deadband reconciliation reads the static pair alone, so this is the
/// construction-time check that can see the surviving tier; the run's
/// cross-tier count is the backstop for the kinds this scan cannot read.
pub(crate) fn cross_tier_setpoint_warnings(
    equipment: &str,
    config: &hares_equipment::EquipmentConfig,
) -> Vec<hares_types::Warning> {
    use hares_types::ScheduleSourceConfig;

    let hares_equipment::ConfigPayload::Typed { data, .. } = &config.payload else {
        return Vec::new();
    };
    let Some(sp) = data.get(SETPOINT_OBJECT_KEY).and_then(Value::as_object) else {
        return Vec::new();
    };
    // A `*_setpoint_c` the resolver seeded from the axis's own schedule
    // source is not a user-named constant: the source is the surviving
    // tier and the scan reads it directly below. Only an axis with no
    // active source (a genuine constant, an override's among them) is a
    // named constant here.
    let named_constant = |side: &str| {
        match sp.get(&format!("{side}_setpoint_source")) {
            None | Some(Value::Null) => {}
            Some(_) => return None,
        }
        match sp.get(&format!("{side}_setpoint_c")) {
            None | Some(Value::Null) => None,
            Some(value) => value.as_f64(),
        }
    };
    let surviving_source = |side: &str| match sp.get(&format!("{side}_setpoint_source")) {
        None | Some(Value::Null) => None,
        Some(value) => serde_json::from_value::<ScheduleSourceConfig>(value.clone()).ok(),
    };
    let mut warnings = Vec::new();
    // Heating named against the surviving cooling schedule: the schedule's
    // coldest step below the constant asks heating and cooling at once.
    if let (Some(heating_c), (min_c, _)) = (
        named_constant("heating"),
        surviving_source("cooling")
            .and_then(|source| schedule_source_extremes(&source))
            .unwrap_or((f64::INFINITY, f64::NEG_INFINITY)),
    ) && min_c < heating_c
    {
        warnings.push(hares_types::Warning::new(
            equipment,
            format!(
                "the heating setpoint constant {heating_c} °C crosses the surviving cooling \
                 schedule's coldest step {min_c} °C: the tiers ask heating and cooling at \
                 once, the collision the init's static check cannot see; the run counts \
                 every step both deliver"
            ),
        ));
    }
    // Cooling named against the surviving heating schedule: the schedule's
    // warmest step above the constant asks both at once.
    if let (Some(cooling_c), (_, max_c)) = (
        named_constant("cooling"),
        surviving_source("heating")
            .and_then(|source| schedule_source_extremes(&source))
            .unwrap_or((f64::INFINITY, f64::NEG_INFINITY)),
    ) && max_c > cooling_c
    {
        warnings.push(hares_types::Warning::new(
            equipment,
            format!(
                "the cooling setpoint constant {cooling_c} °C crosses the surviving heating \
                 schedule's warmest step {max_c} °C: the tiers ask heating and cooling at \
                 once, the collision the init's static check cannot see; the run counts \
                 every step both deliver"
            ),
        ));
    }
    warnings
}

/// The water heaters read one efficiency ahead of its alternative
/// spelling: the gas tank reads `conversion_efficiency` ahead of the
/// EF/UEF test-procedure fields, and the tankless reads `energy_factor`
/// ahead of `uniform_energy_factor`. An override that sets the shadowed
/// field to a value could never apply on a config that carries the
/// winner: it is rejected naming the field that shadows it instead of
/// being accepted and silently ignored. A `null` override names no value
/// (it unsets the field), so it is never shadowed.
///
/// The winner's value is the layers' effective one, the read the shadow
/// removals run: the highest layer's last word (a null included), then the
/// layer beneath, then the resolution's carried in the merged payload. A
/// higher-layer null on the winner unsets it, so the shadowed field's
/// override beside it is the control's value and is not refused by the
/// value the null replaced.
fn reject_shadowed_wh_efficiency(
    type_name: &str,
    merged: &Map<String, Value>,
    layers: hares_input::hpxml::OverrideLayers<'_>,
    key: &str,
    value: &Value,
    equipment: &str,
) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let shadowing = match type_name {
        "Gas Water Heater" if key == "energy_factor" || key == "uniform_energy_factor" => {
            "conversion_efficiency"
        }
        "Tankless Water Heater" if key == "uniform_energy_factor" => "energy_factor",
        _ => return Ok(()),
    };
    if layered_value(merged, layers, shadowing).is_some_and(|value| !value.is_null()) {
        return Err(HaresError::Equipment(format!(
            "equipment '{equipment}': an override of '{key}' cannot apply while the \
             config carries '{shadowing}', which the water heater reads ahead of \
             '{key}'; override '{shadowing}' or remove it from the config"
        )));
    }
    Ok(())
}

/// The per-stage table a multi-speed cooling or heating config's rated
/// scalar is shadowed by, when the config's init reads the table ahead of
/// the scalar: `None` for every other class and field.
fn stage_table_for_scalar(type_name: &str, key: &str) -> Option<&'static str> {
    match (type_name, key) {
        ("Central AC", "capacity_w") => Some("stage_capacities_w"),
        ("Central AC", "eir") => Some("stage_eirs"),
        ("Central AC", "shr") => Some("stage_shrs"),
        ("ASHP Heater", "heating_capacity_w") => Some("stage_heating_capacities_w"),
        ("ASHP Heater", "heating_eir") => Some("stage_heating_eirs"),
        ("ASHP Cooler", "cooling_capacity_w") => Some("stage_cooling_capacities_w"),
        ("ASHP Cooler", "cooling_eir") => Some("stage_cooling_eirs"),
        _ => None,
    }
}

/// A multi-speed unit's stage table is the channel its init builds the
/// capacity and efficiency ladder from, one entry per stage; the rated
/// scalar beside it is the fallback a config WITHOUT the table reads (the
/// init's `if let Some(stages) = ... else vec![scalar]`). An override that
/// sets the scalar on a config carrying the table could never be the
/// value the unit runs with: it is refused naming the table instead of
/// being accepted and dropped, the water heater efficiency pair's rule one
/// equipment family over. An override of the table itself is the live
/// channel and applies per stage.
///
/// The table is read through the layers' effective value, so a layer that
/// unsets it (a `null` beside the scalar in one entry, or a higher layer's
/// `null`) leaves the scalar the control's value and is not refused; a
/// `null` scalar names no value and is never refused.
fn reject_shadowed_stage_scalar(
    type_name: &str,
    merged: &Map<String, Value>,
    layers: hares_input::hpxml::OverrideLayers<'_>,
    key: &str,
    value: &Value,
    equipment: &str,
) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let Some(table) = stage_table_for_scalar(type_name, key) else {
        return Ok(());
    };
    if layered_value(merged, layers, table).is_some_and(|value| !value.is_null()) {
        return Err(HaresError::Equipment(format!(
            "equipment '{equipment}': an override of '{key}' cannot apply while the \
             config carries the stage table '{table}', which the unit reads ahead of \
             '{key}'; override '{table}' (per stage) or unset it with a null to use \
             '{key}' as the single-stage value"
        )));
    }
    Ok(())
}

/// Validate equipment-override keys against the equipment population at
/// the assembly boundary where the population is known.
///
/// Every key must be the `"all"`/`"*"` wildcard, a reserved `envelope` or
/// `natural_ventilation` key, an equipment class name, or an instance-qualified name of a unit
/// whose config is built through the override merge. An unknown key (for
/// example an HPXML `SystemIdentifier` like `"ReproEV1"`, which never
/// matches a spec name, because overrides are matched by class or instance
/// name, and the EV resolver names every EV spec `"EV"` regardless of its
/// SystemIdentifier) was previously a silent no-op: the override quietly
/// missed and the equipment ran its defaults, exactly the silent-
/// substitution failure mode the loud-error rule forbids at parse and
/// assembly boundaries. `unhandled_names` are spec names that exist in the
/// population but are consumed outside the registry (no override channel);
/// an override keyed by one of those is the same silent no-op and is
/// rejected with the reason. A key that collides with a reserved key,
/// names more than one target, or names a class and an instance at once is
/// ambiguous and is rejected rather than silently applied to the wrong
/// unit. Every rejection lists the valid targets, sorted and deduplicated.
pub(crate) fn validate_equipment_override_keys(
    overrides: &Value,
    population: &[hares_input::EquipmentSpec],
    unhandled_names: &[&str],
) -> Result<()> {
    use std::collections::{BTreeMap, BTreeSet};

    // A non-object payload (a bare string, array, or number, reachable
    // from the Python surface, which converts any Python object into the
    // `overrides` field) can never name an equipment, so it would silently
    // no-op the entire override channel: `overrides = "ReproEV1"` is the
    // same silent miss an unknown key produces, opened by a payload type
    // the per-key loop below never sees keys from. The canonical
    // "no overrides" is `overrides: None` (upstream wraps it into an
    // empty object); `Some(Null)` is a misconfiguration of the same class
    // and is rejected with everything else non-object. The same rule the
    // `zip` override channel already enforces ("must be an object", above).
    let Value::Object(root) = overrides else {
        return Err(non_object_overrides(overrides));
    };

    // Deterministic indices over the final population, built once. A spec
    // is a valid class target unless its class is handled outside the
    // override channel; an instance-qualified key is valid only for a spec
    // whose instance name differs from its class name.
    let unhandled_classes: BTreeSet<&str> = unhandled_names.iter().copied().collect();
    let mut unhandled_targets: BTreeSet<&str> = unhandled_classes.clone();
    let mut overridable_classes: BTreeSet<&str> = BTreeSet::new();
    let mut instance_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for spec in population {
        if unhandled_classes.contains(spec.name.as_str()) {
            if let Some(instance) = spec.distinct_instance_name() {
                unhandled_targets.insert(instance);
            }
            continue;
        }
        overridable_classes.insert(spec.name.as_str());
        if let Some(instance) = spec.distinct_instance_name() {
            *instance_counts.entry(instance).or_insert(0) += 1;
        }
    }
    let overridable_display: BTreeSet<&str> = overridable_classes
        .iter()
        .copied()
        .chain(instance_counts.keys().copied())
        .collect();
    let names = overridable_display
        .iter()
        .copied()
        .collect::<Vec<_>>()
        .join(", ");

    for key in root.keys() {
        let key = key.as_str();
        // The reserved keys (`all`/`*`, `envelope` and `natural_ventilation`) are not equipment
        // names. An equipment that happens to share one of those names can
        // never be targeted: the key is the reserved channel, so the
        // collision is rejected.
        if hares_input::hpxml::WILDCARD_OVERRIDE_KEYS.contains(&key)
            || key == hares_input::ENVELOPE_OVERRIDE_KEY
            || key == hares_input::NATURAL_VENTILATION_OVERRIDE_KEY
        {
            if overridable_classes.contains(key)
                || instance_counts.contains_key(key)
                || unhandled_targets.contains(key)
            {
                return Err(HaresError::Equipment(format!(
                    "equipment override key '{key}' collides with the reserved override key of \
                     the same name; give the equipment a distinct name: {names}"
                )));
            }
            continue;
        }
        // A key that names more than one target applies to whichever unit
        // the map iteration reaches first: reject it as ambiguous.
        let duplicate_instance = instance_counts.get(key).copied().unwrap_or(0) > 1;
        let class_and_instance =
            overridable_classes.contains(key) && instance_counts.contains_key(key);
        let unhandled_and_overridable = unhandled_targets.contains(key)
            && (overridable_classes.contains(key) || instance_counts.contains_key(key));
        if duplicate_instance || class_and_instance || unhandled_and_overridable {
            return Err(HaresError::Equipment(format!(
                "equipment override key '{key}' is ambiguous across multiple targets; give the \
                 equipment a distinct instance name: {names}"
            )));
        }
        if overridable_classes.contains(key) || instance_counts.contains_key(key) {
            continue;
        }
        if unhandled_targets.contains(key) {
            return Err(HaresError::Equipment(format!(
                "equipment override key '{key}' names a spec handled outside \
                 the equipment override path and cannot be overridden; \
                 overridable equipment names: {names}"
            )));
        }
        return Err(HaresError::Equipment(format!(
            "unknown equipment override key '{key}': overrides are matched by \
             equipment class or instance name, not SystemIdentifier; overridable \
             equipment names: {names}"
        )));
    }
    Ok(())
}

pub(crate) fn duration_to_u32_secs(duration: Duration) -> Result<u32> {
    let secs = duration.num_seconds();
    if secs <= 0 {
        return Err(HaresError::Io(format!(
            "duration must be positive seconds, got {secs}"
        )));
    }
    u32::try_from(secs)
        .map_err(|_| HaresError::Io(format!("duration seconds exceed u32 range: {secs}")))
}

pub(crate) fn required_path(kwargs: &HashMap<String, Value>, key: &str) -> Result<PathBuf> {
    let value = kwargs
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| HaresError::Io(format!("missing required kwarg `{key}`")))?;
    Ok(PathBuf::from(value))
}

pub(crate) fn required_datetime(
    kwargs: &HashMap<String, Value>,
    key: &str,
) -> Result<DateTime<FixedOffset>> {
    let value = kwargs
        .get(key)
        .ok_or_else(|| HaresError::Io(format!("missing required kwarg `{key}`")))?;
    if let Some(text) = value.as_str() {
        let dt = DateTime::parse_from_rfc3339(text).map_err(|err| {
            HaresError::Io(format!("failed parsing `{key}` as RFC3339 datetime: {err}"))
        })?;
        return Ok(dt);
    }
    if let Some(epoch) = value.as_i64() {
        let dt = DateTime::from_timestamp(epoch, 0)
            .map(|dt| dt.fixed_offset())
            .ok_or_else(|| HaresError::Io(format!("invalid epoch timestamp for `{key}`")))?;
        return Ok(dt);
    }
    Err(HaresError::Io(format!(
        "unsupported datetime format for `{key}`"
    )))
}

pub(crate) fn required_duration(kwargs: &HashMap<String, Value>, key: &str) -> Result<Duration> {
    let value = kwargs
        .get(key)
        .ok_or_else(|| HaresError::Io(format!("missing required kwarg `{key}`")))?;
    if let Some(secs) = value.as_i64() {
        if secs <= 0 {
            return Err(HaresError::Io(format!(
                "`{key}` must be positive seconds, got {secs}"
            )));
        }
        return Ok(Duration::seconds(secs));
    }
    if let Some(text) = value.as_str() {
        let secs: i64 = text.parse().map_err(|err| {
            HaresError::Io(format!("failed parsing `{key}` duration seconds: {err}"))
        })?;
        if secs <= 0 {
            return Err(HaresError::Io(format!(
                "`{key}` must be positive seconds, got {secs}"
            )));
        }
        return Ok(Duration::seconds(secs));
    }
    Err(HaresError::Io(format!(
        "unsupported duration format for `{key}`"
    )))
}

/// Map HPXML `<SiteType>` to [`TerrainClass`] for the wind on every leakage
/// path. A file without one is suburban, OS-HPXML v1.12.0's default
/// (defaults.rb:817-818). The parser rejects a value outside HPXML's rural,
/// suburban and urban, so no other case reaches the resolver.
pub(crate) fn site_type_to_terrain(
    site_type: Option<&hares_input::hpxml::SiteType>,
) -> hares_physics::infiltration::TerrainClass {
    use hares_input::hpxml::SiteType;
    use hares_physics::infiltration::TerrainClass;
    match site_type {
        Some(SiteType::Rural) => TerrainClass::Rural,
        Some(SiteType::Urban) => TerrainClass::Urban,
        Some(SiteType::Suburban) | None => TerrainClass::Suburban,
    }
}

/// The convective roughness class of a boundary's outside face, and a
/// warning when its HPXML names no material. Only an outdoor face reads it
/// (any other face has no forced convection, and the class returned for it
/// is never used). Walls and rim joists read their `Siding`, roofs their
/// `RoofType`, foundation walls their `Type`
/// ([`hares_physics::film_coefficients::outside_layer_roughness`]). Glazing
/// is glass, the Engineering Reference's Very Smooth example (its films come
/// from the U-factor decomposition in any case). Doors, floors and slabs
/// have no material element in HPXML and take OS-HPXML v1.12.0's `Rough`
/// (model.rb:49, :95) without a warning, since no input is missing.
pub(super) fn boundary_outside_roughness(
    bd: &hares_input::hpxml::Boundary,
    exterior: hares_physics::film_coefficients::ZoneLabel,
) -> Result<(
    hares_physics::film_coefficients::SurfaceRoughness,
    Option<String>,
)> {
    use hares_input::hpxml::BoundaryType;
    use hares_physics::film_coefficients::{
        OutsideLayer, SurfaceRoughness, ZoneLabel, outside_layer_roughness,
    };
    if exterior != ZoneLabel::Outdoor {
        return Ok((SurfaceRoughness::Rough, None));
    }
    let layer = match &bd.boundary_type {
        BoundaryType::Wall | BoundaryType::RimJoist => OutsideLayer::Siding,
        BoundaryType::Roof => OutsideLayer::Roof,
        BoundaryType::FoundationWall => OutsideLayer::FoundationWall,
        BoundaryType::Window | BoundaryType::Skylight => {
            return Ok((SurfaceRoughness::VerySmooth, None));
        }
        BoundaryType::Door | BoundaryType::Floor | BoundaryType::Slab => {
            return Ok((SurfaceRoughness::Rough, None));
        }
        BoundaryType::Other(kind) => {
            return Err(HaresError::Dwelling(format!(
                "boundary '{}' of unrecognised type '{kind}' faces outdoors; its outside \
                 convection is undefined",
                bd.id
            )));
        }
    };
    let (class, warning) = outside_layer_roughness(layer, bd.finish_type.as_deref())
        .map_err(|e| HaresError::Physics(format!("boundary '{}': {e}", bd.id)))?;
    Ok((class, warning.map(|w| format!("boundary '{}': {w}", bd.id))))
}

/// The construction warnings the envelope's inputs raise: each outdoor
/// boundary whose HPXML names no outside material, a site with no
/// `SiteType` (suburban, OS-HPXML's default, defaults.rb:817-818) and one
/// with no `ShieldingofHome` (OS-HPXML's default, defaults.rb:822-830).
///
/// # Errors
///
/// An outdoor boundary's material that is not an HPXML value.
pub(crate) fn envelope_input_warnings(building: &Building) -> Result<Vec<hares_types::Warning>> {
    let mut warnings = Vec::new();
    for bd in &building.boundaries {
        let (_, exterior_type) = boundary_endpoint_zone_types(building, bd)?;
        let exterior = zone_type_to_label(&bd.id, &exterior_type)?;
        if let (_, Some(message)) = boundary_outside_roughness(bd, exterior)? {
            warnings.push(hares_types::Warning::new("envelope", message));
        }
    }
    if building.site.site_type.is_none() {
        warnings.push(hares_types::Warning::new(
            "envelope",
            "the building gives no SiteType; the wind terrain is suburban, OS-HPXML's default \
             (defaults.rb:817-818)",
        ));
    }
    if building.site.shielding_of_home.is_none() {
        // The warning carries the resolved default's class, so it fires
        // only where the default resolves: a building with neither
        // ShieldingofHome nor ResidentialFacilityType is the infiltration
        // methods' error (they name the facility type when one of them
        // reads the shielding); a dwelling whose infiltration reads no
        // shielding needs neither.
        if let Ok(shielding) =
            shielding_to_class(None, building.residential_facility_type.as_deref())
        {
            warnings.push(hares_types::Warning::new(
                "envelope",
                format!(
                    "the building gives no ShieldingofHome; the shielding is {shielding:?}, \
                     OS-HPXML's default for this facility type (defaults.rb:822-830)"
                ),
            ));
        }
    }
    Ok(warnings)
}

/// Map HPXML `<ShieldingofHome>` to [`ShieldingClass`].
///
/// Walker & Wilson (1998) Table 3; ResStock `airflow.get_aim2_shelter_coefficient`.
/// A file without one takes OS-HPXML v1.12.0's default (defaults.rb:822-830):
/// well-shielded for an apartment unit or single-family attached home,
/// normal otherwise; [`envelope_input_warnings`] reports it. The parser
/// rejects any other value. The default reads the residential facility
/// type; a building with no `ShieldingofHome` and no
/// `ResidentialFacilityType` either is a `MissingField` naming the
/// facility type: the element is a required input of the reference
/// (workflow_inputs.rst:622, "Yes" in the required column), and its
/// absence leaves the default unevaluable.
///
/// # Errors
///
/// [`HaresError::Dwelling`] naming `ResidentialFacilityType` when neither
/// element is present.
pub(crate) fn shielding_to_class(
    shielding: Option<&hares_input::hpxml::ShieldingOfHome>,
    residential_facility_type: Option<&str>,
) -> Result<hares_physics::infiltration::ShieldingClass> {
    use hares_input::hpxml::ShieldingOfHome;
    use hares_physics::infiltration::ShieldingClass;
    match shielding {
        Some(ShieldingOfHome::Exposed) => Ok(ShieldingClass::Exposed),
        Some(ShieldingOfHome::WellShielded) => Ok(ShieldingClass::WellShielded),
        Some(ShieldingOfHome::Normal) => Ok(ShieldingClass::Normal),
        None => match residential_facility_type {
            Some("apartment unit" | "single-family attached") => Ok(ShieldingClass::WellShielded),
            Some(_) => Ok(ShieldingClass::Normal),
            None => Err(HaresError::Dwelling(
                "BuildingSummary/BuildingConstruction/ResidentialFacilityType: the building \
                 declares no ShieldingofHome, whose default reads the residential facility \
                 type (OS-HPXML v1.12.0 defaults.rb:822-830: well-shielded for an apartment \
                 unit or single-family attached home, normal otherwise), and declares no \
                 facility type either; name the facility type or declare the shielding"
                    .to_string(),
            )),
        },
    }
}

/// The flue-or-chimney flag OpenStudio-HPXML defaults when the HPXML's air
/// infiltration measurement declares none (v1.12.0
/// `HPXMLtoOpenStudio/resources/defaults.rb:5096-5132`,
/// `get_flue_or_chimney_in_conditioned_space`, applied at
/// defaults.rb:3418-3421): true when a non-electric heating system of the
/// atmospheric types (furnace, boiler, wall furnace, floor furnace, stove,
/// space heater; HARES resolves the wall furnace, floor furnace and stove
/// into its furnace class) sits in conditioned space with an AFUE or
/// percent efficiency below 0.89; true when a non-electric fireplace sits
/// in conditioned space (a type HARES does not resolve, so no spec reaches
/// that arm); true when a non-electric water heater sits in conditioned
/// space whose energy factor, or the equivalent calculated from its
/// uniform energy factor (`resources/waterheater.rb:1557-1577`
/// `calc_ef_from_uef`), is below 0.63; false otherwise. The combi tank
/// types are excluded: their boiler is the heating system checked above
/// (defaults.rb:5119-5120), so HARES's indirect tank is not a water heater
/// arm here either. A non-electric water heater in conditioned space with
/// no efficiency declared falls to true, the reference's own fall-through.
///
/// "In conditioned space" reads the spec's resolved zone: the zone it
/// serves is the conditioned zone (the merged conditioned foundation is
/// part of it); a system serving no declared zone is resolved to the
/// conditioned zone at init and reads conditioned here. The efficiency
/// each system's arm reads is the POST-merge one: the value an override
/// layer's instance entry, else its class entry, else the wildcard, sets
/// over the spec's resolved payload, so the flag follows the efficiency the
/// engine runs (an
/// `afue` override on a furnace whose resolved AFUE sits below 0.89 can
/// lift the system out of the flue, and one above 0.89 can drop a
/// system into it).
pub(crate) fn flue_or_chimney_in_conditioned_space(
    env: &EnvironmentState,
    building: &Building,
    specs: &[hares_input::EquipmentSpec],
    overrides: &Value,
) -> Result<bool> {
    use hares_types::FuelType;

    let override_root = overrides.as_object();
    // The spec's zone_id is the environment zone's id (one past the
    // building zone's index, environment.rs's ZoneId(idx + 1)); the
    // conditioned-space test reads the building zone it names. A spec
    // serving no declared zone resolves to the conditioned zone at init
    // and reads conditioned here.
    let zone_is_conditioned = |spec: &hares_input::EquipmentSpec| {
        let Some(zone_id) = spec_zone_id(spec) else {
            return true;
        };
        match env
            .zones
            .iter()
            .position(|zone| zone.id.0 as usize == zone_id)
        {
            Some(index) => building.zones.get(index).is_some_and(|zone| {
                zone.kind == hares_types::SpaceKind::Indoor
                    && zone.conditioning == hares_types::Conditioning::Conditioned
            }),
            None => true,
        }
    };
    let empty_root = Map::new();
    for spec in specs {
        let atmospheric_heating = matches!(spec.name.as_str(), "Gas Furnace" | "Gas Boiler");
        if !atmospheric_heating
            && spec.name != "Gas Water Heater"
            && spec.name != "Tankless Water Heater"
            && spec.name != "Gas Tankless Water Heater"
            && spec.name != "Heat Pump Water Heater"
        {
            continue;
        }
        if spec.fuel_type == FuelType::Electric {
            continue;
        }
        if !zone_is_conditioned(spec) {
            continue;
        }
        // The efficiency the merged config carries: the override layers'
        // value when one reaches the spec (the merge writes it over the
        // payload), else the resolved payload's.
        let layers = hares_input::hpxml::override_layers_for_spec(
            override_root.unwrap_or(&empty_root),
            spec,
        )?;
        let effective_value = |key: &str| -> Option<f64> {
            match override_layer_value(layers, key) {
                Some(value) => value.as_f64(),
                None => spec_payload_f64(spec, key),
            }
        };
        if atmospheric_heating {
            // The AFUE or percent efficiency, typed payload first, then
            // the raw parameter bag a spec pending autosizing carries
            // (the units are read beside it and both thresholds are
            // 0.89, the rule's "AFUE/Percent").
            let afue = effective_value("afue").or_else(|| effective_value("heating_efficiency"));
            if afue.is_none_or(|afue| afue < 0.89) {
                return Ok(true);
            }
            continue;
        }
        let energy_factor = effective_value("energy_factor");
        let effective = energy_factor.or_else(|| {
            effective_value("uniform_energy_factor").map(|uef| calc_ef_from_uef(&spec.name, uef))
        });
        if effective.is_none_or(|ef| ef < 0.63) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A value from a spec's typed payload or raw parameters. A present typed
/// value is authoritative, including an explicit null landed by the
/// spec-level override channel. Only an omitted field falls back to the raw
/// bag a spec pending autosizing carries.
fn spec_payload_value<'a>(spec: &'a hares_input::EquipmentSpec, key: &str) -> Option<&'a Value> {
    if let Some(typed) = &spec.typed_config
        && let ConfigPayload::Typed { data, .. } = &typed.payload
        && let Some(value) = data.get(key)
    {
        return Some(value);
    }
    spec.parameters.get(key)
}

/// The `zone_id` a spec's typed payload or raw parameters carry.
fn spec_zone_id(spec: &hares_input::EquipmentSpec) -> Option<usize> {
    spec_payload_value(spec, "zone_id")
        .and_then(Value::as_u64)
        .and_then(|zone_id| usize::try_from(zone_id).ok())
}

/// The `f64` a spec's typed payload or raw parameters carry at `key`.
fn spec_payload_f64(spec: &hares_input::EquipmentSpec, key: &str) -> Option<f64> {
    spec_payload_value(spec, key).and_then(Value::as_f64)
}

/// The energy factor equivalent of a uniform energy factor
/// (`resources/waterheater.rb:1557-1577`, `calc_ef_from_uef`), by the
/// water heater's class: a fuel storage tank's
/// `0.9066 * uef + 0.0711`, a tankless water heater's UEF itself. (The
/// electric and heat-pump forms are unreachable here: an electric water
/// heater is skipped by fuel before the efficiency reads.)
fn calc_ef_from_uef(class: &str, uef: f64) -> f64 {
    if class.contains("Tankless") {
        uef
    } else {
        0.9066 * uef + 0.0711
    }
}

/// Check if any Foundation zone has `vented == true` (vented crawlspace).
///
/// Used to select [`FoundationLeakageClass`] for AIM-2 leakage distribution.
pub(crate) fn has_vented_crawlspace(building: &Building) -> bool {
    building
        .zones
        .iter()
        .any(|z| z.kind == hares_types::SpaceKind::Foundation && z.vented)
}

pub(crate) fn json_value_to_config_value(value: &serde_json::Value) -> Option<ConfigValue> {
    match value {
        serde_json::Value::Number(n) => n.as_f64().map(ConfigValue::Float),
        serde_json::Value::String(s) => Some(ConfigValue::Text(s.clone())),
        serde_json::Value::Bool(b) => Some(ConfigValue::Bool(*b)),
        serde_json::Value::Array(arr) => {
            let floats: Vec<f64> = arr.iter().filter_map(|v| v.as_f64()).collect();
            if floats.len() == arr.len() {
                Some(ConfigValue::FloatArray(floats))
            } else {
                None
            }
        }
        _ => None,
    }
}
#[cfg(test)]
pub(super) mod tests {
    use serde_json::{Map, Value, json};

    use hares_equipment::{
        ConfigPayload, SetpointReconciliation,
        hvac::heating_config::{
            DuctConfig, ElectricBaseboardConfig, GasFurnaceConfig, HvacSetpointConfig,
            IdealHvacConfig,
        },
    };
    use hares_input::hpxml::{Boundary, BoundaryType, Window, Zone, ZoneType};
    use hares_types::FuelType;

    use super::{
        apply_envelope_scales, apply_hvac_load_fraction_overrides_for_autosize,
        apply_spec_bag_to_typed_config, boundary_endpoint_zone_types, boundary_is_indoor_interzone,
        building_to_boundary_inputs, building_to_zone_inputs, chrono_to_std_duration,
        derive_partition_finish_layers, duration_to_u32_secs, equipment_config_from_spec,
        merged_equipment_config, override_constant_setpoint_value, resolve_exterior,
        resolve_interior_zone_idx, validate_equipment_override_keys, validate_wildcard_override,
        zone_type_to_label,
    };
    use hares_types::HaresError;

    fn legacy_zone_ref(zone_type: &ZoneType) -> hares_types::ZoneRef {
        match zone_type {
            ZoneType::Conditioned => hares_types::ZoneRef::modelled("conditioned"),
            ZoneType::Attic => hares_types::ZoneRef::modelled("attic"),
            ZoneType::Garage => hares_types::ZoneRef::modelled("garage"),
            ZoneType::Foundation => hares_types::ZoneRef::modelled("foundation"),
            ZoneType::Outdoor => hares_types::ZoneRef::Outdoor,
            ZoneType::Ground => hares_types::ZoneRef::Ground,
            ZoneType::Adjacent => hares_types::ZoneRef::Adiabatic,
            ZoneType::Other(raw) => hares_types::ZoneRef::Other(raw.clone()),
        }
    }

    fn zone_for_legacy_type(zone_type: &ZoneType) -> Zone {
        let (key, kind, conditioning) = match zone_type {
            ZoneType::Conditioned => (
                "conditioned",
                hares_types::SpaceKind::Indoor,
                hares_types::Conditioning::Conditioned,
            ),
            ZoneType::Attic => (
                "attic",
                hares_types::SpaceKind::Attic,
                hares_types::Conditioning::Unconditioned,
            ),
            ZoneType::Garage => (
                "garage",
                hares_types::SpaceKind::Garage,
                hares_types::Conditioning::Unconditioned,
            ),
            ZoneType::Foundation => (
                "foundation",
                hares_types::SpaceKind::Foundation,
                hares_types::Conditioning::Unconditioned,
            ),
            other => panic!("{other:?} is not a modelled zone type"),
        };
        Zone {
            key: hares_types::ZoneKey::from(key),
            kind,
            conditioning,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        }
    }

    #[test]
    fn envelope_scales_multiply_material_exterior_extra_resistance() {
        use hares_envelope::{BoundaryInput, ExteriorTarget, GroundDriver};

        let building = minimal_building(
            Vec::new(),
            vec![furniture_boundary("wall", ZoneType::Conditioned)],
        );
        let mut inputs = vec![BoundaryInput {
            area_m2: 10.0,
            interior_zone_idx: 0,
            exterior: ExteriorTarget::Outdoor,
            material_layers: Vec::new(),
            precomputed_rc: Vec::new(),
            exterior_extra_r_m2_k_w: 0.5,
            fallback_r_m2_k_w: 2.0,
            r_film_interior_m2_k_w: 0.12,
            r_film_exterior_m2_k_w: 0.03,
            framing_factor: None,
            interior_emissivity: 0.9,
            exterior_emissivity: 0.9,
            ground_driver: GroundDriver::legacy_kusuda(0.0),
            reported_r_total_m2_k_w: None,
            #[cfg(feature = "observe")]
            used_default_r: false,
        }];
        let scales = hares_input::EnvelopeScales {
            opaque_r_scale: 2.0,
            thermal_mass_scale: 1.0,
            ..hares_input::EnvelopeScales::default()
        };
        apply_envelope_scales(&building, &mut inputs, &scales);
        assert_eq!(
            inputs[0].exterior_extra_r_m2_k_w.to_bits(),
            1.0f64.to_bits()
        );
        assert_eq!(inputs[0].fallback_r_m2_k_w.to_bits(), 4.0f64.to_bits());
    }

    // ── zone capacitance multiplier tests ──────────────────────────────

    pub(crate) fn minimal_building(
        zones: Vec<Zone>,
        boundaries: Vec<Boundary>,
    ) -> hares_input::Building {
        hares_input::Building {
            site: hares_input::hpxml::Site {
                elevation_m: None,
                site_type: None,
                shielding_of_home: None,
                latitude_deg: None,
                longitude_deg: None,
                utc_offset_h: None,
                dst_observed: None,
                dst_window: None,
            },
            zones,
            boundaries,
            windows: Vec::new(),
            skylights: Vec::new(),
            infiltration_ach50: None,
            infiltration_cfm50: None,
            infiltration_ach_natural: None,
            infiltration_cfm_natural: None,
            infiltration_ela_cm2: None,
            infiltration_constant_ach: Some(0.0),
            hvac_capacity_w: None,
            seer2: None,
            hspf2: None,
            water_heater_setpoint_c: None,
            heating_weekday_setpoints_c: None,
            heating_weekend_setpoints_c: None,
            cooling_weekday_setpoints_c: None,
            cooling_weekend_setpoints_c: None,
            battery_round_trip_efficiency: None,
            pv_tilt_deg: None,
            electric_panels: Vec::new(),
            conditioned_volume_m3: 400.0,
            ceiling_height_m: 2.5,
            infiltration_height_m: None,
            floors_above_grade: 1.0,
            has_flue_or_chimney: None,
            foundation_name: None,
            conditioned_foundation_merged: false,
            conditioned_garage_merged: false,
            residential_facility_type: None,
            temperature_capacitance_multiplier: 7.0,
            defrost_model_type: None,
            hvac_deadband_c: None,
            climate_zone_iecc: None,
            soil_conductivity_w_m_k: hares_physics::ground::DEFAULT_SOIL_CONDUCTIVITY_W_M_K,
            soil_diffusivity_m2_per_day: hares_physics::ground::DEFAULT_SOIL_DIFFUSIVITY_M2_PER_DAY,
            soil_volumetric_heat_capacity_j_m3_k: None,
            details_xml: hares_input::hpxml::building::XmlNode {
                name: "root".into(),
                attrs: Default::default(),
                text: String::new(),
                children: vec![],
            },
            unavailable_periods: Vec::new(),
            parse_warnings: Vec::new(),
            eri_calculation_version: None,
            ventilation_flow_schedule_col: None,
            ventilation_flow_schedule_values: Vec::new(),
            doorways: Vec::new(),
            space_manual_j_inputs: Vec::new(),
            building_manual_j_inputs: hares_input::hpxml::building::ManualJDesignInputs::default(),
            occupancy_bindings: Vec::new(),
            has_zone_manifest: false,
            ventilation_flow_schedule_combination:
                hares_envelope::ScheduledVentilationCombination::Quadrature,
        }
    }

    fn furniture_boundary(id: &str, zone_type: ZoneType) -> Boundary {
        Boundary {
            exterior_override: None,
            id: id.to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 10.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: legacy_zone_ref(&zone_type),
            exterior: legacy_zone_ref(&zone_type),
            material_layers: Vec::new(),
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    /// OS-HPXML's one temperature capacitance multiplier applies to every
    /// zone, attic, garage and foundation included, whether or not the zone
    /// also carries furniture mass (simcontrols.rb:27-28, and the furniture
    /// InternalMass of constructions.rb:1835 alongside it).
    #[test]
    fn every_zone_takes_the_building_capacitance_multiplier() {
        let zone_types = [
            ZoneType::Conditioned,
            ZoneType::Attic,
            ZoneType::Garage,
            ZoneType::Foundation,
        ];
        let zones = zone_types.iter().map(zone_for_legacy_type).collect();
        let mut building = minimal_building(
            zones,
            vec![
                furniture_boundary("conditioned_furniture", ZoneType::Conditioned),
                furniture_boundary("garage_furniture", ZoneType::Garage),
            ],
        );
        building.temperature_capacitance_multiplier = 5.0;
        let zone_inputs = building_to_zone_inputs(&building, zone_types.len());
        for (zone_type, input) in zone_types.iter().zip(&zone_inputs) {
            assert_eq!(
                input.temperature_capacitance_multiplier, 5.0,
                "{zone_type:?}"
            );
        }
    }

    // ── equipment override tests ───────────────────────────────────────

    fn gas_furnace_spec() -> hares_input::EquipmentSpec {
        let typed_cfg = GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: Some(7),
            zone_id: Some(1),
            capacity_w: 12_000.0,
            afue: 0.82,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            fan_power_w: Some(350.0),
            fan_power_w_per_m3_s: None,
            number_of_speeds: 1,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        };
        let parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable furnace config")
            .as_object()
            .cloned()
            .expect("furnace config object");
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Gas Furnace".to_string(),
            fuel_type: FuelType::Gas,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "Gas Furnace".to_string(),
                    "Gas Furnace".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn typed_equipment_override_rejects_unknown_keys() {
        let spec = gas_furnace_spec();
        let overrides = json!({
            "Gas Furnace": {
                "afuee": 0.96
            }
        });

        let err = merged_equipment_config(&spec, &overrides)
            .expect_err("unknown override keys must fail the merge that applies them");
        let msg = err.to_string();

        assert!(msg.contains("Gas Furnace"), "missing equipment name: {msg}");
        assert!(msg.contains("afuee"), "missing unknown key: {msg}");
        assert!(msg.contains("unknown field"), "missing serde error: {msg}");
    }

    #[test]
    fn typed_equipment_override_applies_known_keys() {
        let spec = gas_furnace_spec();
        let overrides = json!({
            "Gas Furnace": {
                "afue": 0.96
            }
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("known override keys must deserialize");

        assert!((cfg.afue - 0.96).abs() < 1e-12);
        assert!((cfg.capacity_w - 12_000.0).abs() < 1e-12);
    }

    /// A three-null bypass override disables a lower layer's configured
    /// bypass: the flat fields deserialize back to `None`, so the unit
    /// initializes with the bypass off rather than inheriting the band.
    #[test]
    fn three_null_bypass_override_disables_a_lower_layer_config() {
        let typed_cfg = hares_equipment::VentilationConfig {
            equipment_id: None,
            zone_id: None,
            flow_rate_m3_s: 0.035,
            fan_power_w: Some(50.0),
            supply_fan_power_w: None,
            exhaust_fan_power_w: None,
            sensible_effectiveness: Some(0.70),
            latent_effectiveness: Some(0.0),
            bypass_temp_min_c: Some(18.0),
            bypass_temp_max_c: Some(24.0),
            bypass_indoor_min_temp_c: Some(20.0),
            defrost_temp_c: None,
            defrost_initial_time_fraction: None,
            defrost_time_increase_rate_per_k: None,
            ventilation_type: Some("hrv".to_string()),
            balanced: None,
            hours_in_operation: None,
        };
        let parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable HRV config")
            .as_object()
            .cloned()
            .expect("HRV config object");
        let spec = hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "HRV".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "HRV".to_string(),
                    "HRV".to_string(),
                    typed_cfg,
                )
                .expect("typed HRV config"),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };

        // The lower layer's bypass survives a merge that does not touch it.
        let kept = merged_equipment_config(&spec, &json!({})).expect("no override");
        let kept_cfg = kept
            .require_typed::<hares_equipment::VentilationConfig>("HRV")
            .expect("typed HRV config");
        assert_eq!(kept_cfg.bypass_temp_min_c, Some(18.0));
        assert_eq!(kept_cfg.bypass_indoor_min_temp_c, Some(20.0));

        // A three-null override disables the whole triple.
        let disabled = merged_equipment_config(
            &spec,
            &json!({"HRV": {
                "bypass_temp_min_c": null,
                "bypass_temp_max_c": null,
                "bypass_indoor_min_temp_c": null
            }}),
        )
        .expect("the null override merges");
        let disabled_cfg = disabled
            .require_typed::<hares_equipment::VentilationConfig>("HRV")
            .expect("typed HRV config");
        assert_eq!(disabled_cfg.bypass_temp_min_c, None);
        assert_eq!(disabled_cfg.bypass_temp_max_c, None);
        assert_eq!(disabled_cfg.bypass_indoor_min_temp_c, None);
    }

    /// The reserved `electrical_bus_id` override reaches the config sidecar
    /// on the raw and typed paths alike, the spec's own field is the
    /// fallback, the override wins over the field, and a malformed value
    /// fails the build rather than silently defaulting to the main bus.
    #[test]
    fn electrical_bus_id_override_reaches_the_config() {
        // Raw path.
        let raw_spec = raw_load_spec("Lighting");
        let raw_merged =
            merged_equipment_config(&raw_spec, &json!({"Lighting": {"electrical_bus_id": 2}}))
                .expect("the raw override merges");
        assert_eq!(raw_merged.electrical_bus_id, hares_types::BusId(2));

        // Typed path.
        let typed_spec = gas_furnace_spec();
        let typed_merged = merged_equipment_config(
            &typed_spec,
            &json!({"Gas Furnace": {"electrical_bus_id": 3}}),
        )
        .expect("the typed override merges");
        assert_eq!(typed_merged.electrical_bus_id, hares_types::BusId(3));

        // The wildcard layer reaches both payload channels through the same
        // reserved sidecar rather than leaking into either payload schema.
        let raw_wildcard =
            merged_equipment_config(&raw_spec, &json!({"all": {"electrical_bus_id": 6}}))
                .expect("the raw wildcard merges");
        assert_eq!(raw_wildcard.electrical_bus_id, hares_types::BusId(6));
        let typed_wildcard =
            merged_equipment_config(&typed_spec, &json!({"*": {"electrical_bus_id": 6}}))
                .expect("the typed wildcard merges");
        assert_eq!(typed_wildcard.electrical_bus_id, hares_types::BusId(6));

        // The spec's own field is the fallback when no override reaches it,
        // on a typed spec as well as a raw one.
        let mut field_spec = raw_load_spec("Lighting");
        field_spec.electrical_bus_id = Some(hares_types::BusId(4));
        let field_merged = merged_equipment_config(&field_spec, &json!({})).expect("no override");
        assert_eq!(field_merged.electrical_bus_id, hares_types::BusId(4));
        let mut typed_field_spec = gas_furnace_spec();
        typed_field_spec.electrical_bus_id = Some(hares_types::BusId(4));
        let typed_field_merged =
            merged_equipment_config(&typed_field_spec, &json!({})).expect("no override");
        assert_eq!(typed_field_merged.electrical_bus_id, hares_types::BusId(4));

        // A sidecar already present on the typed config is the fallback too,
        // matching the ZIP sidecar's precedence.
        let mut typed_sidecar_spec = gas_furnace_spec();
        typed_sidecar_spec
            .typed_config
            .as_mut()
            .expect("typed config")
            .electrical_bus_id = hares_types::BusId(4);
        let typed_sidecar_merged =
            merged_equipment_config(&typed_sidecar_spec, &json!({})).expect("no override");
        assert_eq!(
            typed_sidecar_merged.electrical_bus_id,
            hares_types::BusId(4)
        );

        // The override wins over the spec field.
        let mut both = raw_load_spec("Lighting");
        both.electrical_bus_id = Some(hares_types::BusId(4));
        let both_merged =
            merged_equipment_config(&both, &json!({"Lighting": {"electrical_bus_id": 5}}))
                .expect("the override wins");
        assert_eq!(both_merged.electrical_bus_id, hares_types::BusId(5));

        // A malformed value fails closed.
        let err = merged_equipment_config(
            &raw_spec,
            &json!({"Lighting": {"electrical_bus_id": "one"}}),
        )
        .expect_err("a non-integer bus id must fail");
        assert!(err.to_string().contains("electrical_bus_id"), "{err}");

        // A finite integral float lands like an integer, and an
        // out-of-range value fails closed.
        let float_merged =
            merged_equipment_config(&raw_spec, &json!({"Lighting": {"electrical_bus_id": 1.0}}))
                .expect("an integral float bus id is accepted");
        assert_eq!(float_merged.electrical_bus_id, hares_types::BusId(1));
        let out_of_range = merged_equipment_config(
            &raw_spec,
            &json!({"Lighting": {"electrical_bus_id": 70_000.0}}),
        )
        .expect_err("a bus id beyond u16 must fail");
        assert!(
            out_of_range.to_string().contains("electrical_bus_id"),
            "{out_of_range}"
        );
    }

    /// A non-default load-fraction override on each symmetric heating class
    /// reaches the equipment; the declared fraction no longer scales the
    /// output its runtime publishes (the sequential allocator owns the served
    /// share).
    #[test]
    fn heating_load_fraction_overrides_do_not_scale_runtime_output() {
        let registry = hares_equipment::EquipmentRegistry::new();
        for class in [
            "Gas Furnace",
            "Electric Furnace",
            "Gas Boiler",
            "Electric Boiler",
            "Electric Baseboard",
        ] {
            let spec = crate::input_schema::sample_spec(class)
                .unwrap_or_else(|| panic!("{class} has a sample spec"));
            let overrides = json!({
                (class): {
                    "fraction_load_served": 0.5,
                    "zone_id": 1,
                }
            });
            let merged = merged_equipment_config(&spec, &overrides)
                .unwrap_or_else(|err| panic!("{class} accepts its load-fraction override: {err}"));
            let capacity_w = match &merged.payload {
                ConfigPayload::Typed { data, .. } => data
                    .get("capacity_w")
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| panic!("{class} carries its rated capacity")),
                ConfigPayload::Raw { .. } => panic!("{class} keeps a typed payload"),
            };
            let mut equipment = registry
                .create(class, merged.clone())
                .unwrap_or_else(|err| panic!("{class} constructs: {err}"));
            let mut env = env_with_humidity_zone(1, 0.008);
            env.zones[0].temperature_c = 18.0;
            equipment
                .init(&merged, &env)
                .unwrap_or_else(|err| panic!("{class} initializes: {err}"));
            equipment.update_control(&env);
            let mut ports = hares_types::PortSlots::from_declarations(equipment.ports());
            equipment
                .step(&env, std::time::Duration::from_secs(60), &mut ports)
                .unwrap_or_else(|err| panic!("{class} steps: {err}"));
            let thermal_output_w = equipment
                .core_output()
                .flows
                .thermal_output_w
                .unwrap_or_else(|| panic!("{class} publishes thermal output"));
            assert!(
                (thermal_output_w - capacity_w).abs() < 1e-6,
                "{class}: the 0.5 override must not scale runtime thermal output: \
                 capacity={capacity_w}, output={thermal_output_w}"
            );
        }
    }

    /// A non-default load-fraction override on the room AC reaches the
    /// equipment; the declared fraction no longer scales the electric meter it
    /// publishes (the sequential allocator owns the served share).
    #[test]
    fn room_ac_load_fraction_override_does_not_scale_runtime_metering() {
        let registry = hares_equipment::EquipmentRegistry::new();
        let spec = crate::input_schema::sample_spec("Room AC").expect("Room AC has a sample spec");
        let run = |fraction: f64| -> f64 {
            let overrides = json!({
                "Room AC": {
                    "fraction_load_served": fraction,
                    "zone_id": 1,
                }
            });
            let merged = merged_equipment_config(&spec, &overrides)
                .unwrap_or_else(|err| panic!("Room AC accepts its load-fraction override: {err}"));
            let mut equipment = registry
                .create("Room AC", merged.clone())
                .expect("Room AC constructs");
            let mut env = env_with_humidity_zone(1, 0.008);
            env.zones[0].temperature_c = 28.0;
            equipment.init(&merged, &env).expect("Room AC initializes");
            equipment.update_control(&env);
            let mut ports = hares_types::PortSlots::from_declarations(equipment.ports());
            equipment
                .step(&env, std::time::Duration::from_secs(60), &mut ports)
                .expect("Room AC steps");
            equipment
                .core_output()
                .flows
                .electric_w
                .map(|power| power.net_consumption_w())
                .expect("Room AC publishes electric power")
        };

        let full = run(1.0);
        let half = run(0.5);
        assert!(full > 0.0, "the room AC draws power at fraction 1.0");
        assert!(
            (half - full).abs() < 1e-6,
            "the 0.5 override must not scale the room AC meter: full={full}, half={half}"
        );
    }

    /// An out-of-bounds `fraction_load_served` override fails closed at
    /// equipment initialization for every newly enabled class, naming the
    /// fraction field, rather than being clamped into range.
    #[test]
    fn out_of_bounds_load_fraction_override_fails_equipment_initialization() {
        let registry = hares_equipment::EquipmentRegistry::new();
        for class in [
            "Gas Furnace",
            "Electric Furnace",
            "Gas Boiler",
            "Electric Boiler",
            "Electric Baseboard",
            "Room AC",
        ] {
            let spec = crate::input_schema::sample_spec(class)
                .unwrap_or_else(|| panic!("{class} has a sample spec"));
            for bad in [-0.1, 1.1] {
                let overrides = json!({
                    (class): {
                        "fraction_load_served": bad,
                        "zone_id": 1,
                    }
                });
                let merged = merged_equipment_config(&spec, &overrides).unwrap_or_else(|err| {
                    panic!("{class}: a numeric fraction override merges: {err}")
                });
                let mut equipment = registry
                    .create(class, merged.clone())
                    .unwrap_or_else(|err| panic!("{class} constructs: {err}"));
                let mut env = env_with_humidity_zone(1, 0.008);
                env.zones[0].temperature_c = if class == "Room AC" { 28.0 } else { 18.0 };
                let err = equipment
                    .init(&merged, &env)
                    .expect_err("an out-of-bounds fraction must fail initialization");
                assert!(
                    matches!(err, HaresError::Equipment(_)),
                    "{class}: expected HaresError::Equipment for {bad}, got {err:?}"
                );
                assert!(
                    err.to_string().contains("fraction_load_served"),
                    "{class}: the rejection names the fraction field: {err}"
                );
            }
        }
    }

    fn ideal_hvac_spec() -> hares_input::EquipmentSpec {
        let typed_cfg = IdealHvacConfig {
            zone_id: Some(1),
            heating_capacity_w: Some(10_000.0),
            cooling_capacity_w: Some(10_000.0),
            // The resolver's shape: the HPXML heating system's
            // FractionHeatLoadServed lands on both fraction channels (the
            // typed vocabulary carries the one quantity on both), and the
            // init reads the heating field ahead of the cooling field.
            fraction_heating_load_served: Some(0.9),
            fraction_cooling_load_served: Some(0.9),
            ..IdealHvacConfig::default()
        };
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Ideal HVAC".to_string(),
            fuel_type: FuelType::Electric,
            parameters: serde_json::to_value(&typed_cfg)
                .expect("serializable ideal config")
                .as_object()
                .cloned()
                .expect("ideal config object"),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "Ideal HVAC".to_string(),
                    "Ideal HVAC".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: Some("heating".to_string()),
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    /// The ideal HVAC's fraction fields are two channels for ONE
    /// load-fraction control the init reads the heating field ahead of, so
    /// an override of the cooling field could never apply while the
    /// resolution's heating value stood: the merge removes the field no
    /// override named (the same shadow removal the setpoint's constant
    /// over its schedule source applies), making the overridden field the
    /// tier the init reads. The resolution's own value stays on both
    /// channels when no override reaches either.
    #[test]
    fn an_ideal_fraction_override_removes_the_field_it_shadows() {
        let spec = ideal_hvac_spec();
        let overrides = json!({
            "Ideal HVAC": {
                "fraction_cooling_load_served": 0.5
            }
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<IdealHvacConfig>("Ideal HVAC")
            .expect("the merged config decodes");

        assert_eq!(
            cfg.fraction_cooling_load_served,
            Some(0.5),
            "the override lands on the channel it names"
        );
        assert_eq!(
            cfg.fraction_heating_load_served, None,
            "the resolution's heating value shadows the override at the init: \
             it must be removed so the override is the value the control reads"
        );

        // The heating field's own override shadows symmetrically.
        let overrides = json!({
            "Ideal HVAC": {
                "fraction_heating_load_served": 0.7
            }
        });
        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<IdealHvacConfig>("Ideal HVAC")
            .expect("the merged config decodes");
        assert_eq!(cfg.fraction_heating_load_served, Some(0.7));
        assert_eq!(
            cfg.fraction_cooling_load_served, None,
            "the resolution's cooling value must not shadow the heating override"
        );

        // No override: the resolution's value stands on both channels.
        let merged = merged_equipment_config(&spec, &json!({})).expect("merge must succeed");
        let cfg = merged
            .require_typed::<IdealHvacConfig>("Ideal HVAC")
            .expect("the merged config decodes");
        assert_eq!(
            cfg.fraction_heating_load_served,
            Some(0.9),
            "the resolution's heating value stands"
        );
        assert_eq!(
            cfg.fraction_cooling_load_served,
            Some(0.9),
            "the resolution's cooling value stands beside it"
        );
    }

    /// Autosizing reads the same unshadowed Ideal HVAC fraction as the
    /// runtime merge, on both axes and on the generic key its rebuild reads.
    #[test]
    fn autosize_ideal_fraction_override_uses_the_unshadowed_value_on_both_axes() {
        for overridden_key in [
            "fraction_heating_load_served",
            "fraction_cooling_load_served",
        ] {
            let mut spec = ideal_hvac_spec();
            spec.parameters
                .insert("autosize_heating".to_string(), json!(true));
            spec.parameters
                .insert("autosize_cooling".to_string(), json!(true));
            let overrides = json!({"Ideal HVAC": {overridden_key: 0.4}});
            apply_hvac_load_fraction_overrides_for_autosize(
                std::slice::from_mut(&mut spec),
                &overrides,
            )
            .expect("the Ideal HVAC fraction override lands for autosizing");

            for key in [
                "fraction_heating_load_served",
                "fraction_cooling_load_served",
                "fraction_load_served",
            ] {
                assert_eq!(
                    spec.parameters.get(key).and_then(Value::as_f64),
                    Some(0.4),
                    "{overridden_key}: {key} must carry the unshadowed fraction"
                );
            }
        }
    }

    /// Autosizing must not normalize a differing declared pair into an
    /// acceptable config: the autosizing boundary rejects that ambiguous input.
    #[test]
    fn autosize_preserves_differing_ideal_fraction_rejection() {
        let mut spec = ideal_hvac_spec();
        spec.parameters
            .insert("fraction_cooling_load_served".to_string(), json!(0.8));
        let typed = spec.typed_config.as_mut().expect("typed config");
        let hares_equipment::ConfigPayload::Typed {
            data: Value::Object(fields),
            ..
        } = &mut typed.payload
        else {
            panic!("Ideal HVAC carries a typed object payload");
        };
        fields.insert("fraction_cooling_load_served".to_string(), json!(0.8));
        spec.parameters
            .insert("autosize_heating".to_string(), json!(true));
        spec.parameters
            .insert("autosize_cooling".to_string(), json!(true));

        let err = apply_hvac_load_fraction_overrides_for_autosize(
            std::slice::from_mut(&mut spec),
            &json!({}),
        )
        .expect_err("differing heating and cooling fractions must fail before autosizing");
        let message = err.to_string();
        assert!(
            message.contains("fraction_heating_load_served")
                && message.contains("fraction_cooling_load_served")
                && message.contains("differ"),
            "the rejection must name the differing pair: {message}"
        );
    }

    /// An explicit null on one fraction channel unsets that channel; it
    /// names no value, so it must not remove the other channel's resolved
    /// value. The init then reads the surviving resolved value, exactly as
    /// a null constant leaves the setpoint's schedule source governing.
    #[test]
    fn a_null_ideal_fraction_does_not_remove_the_other_channel() {
        let spec = ideal_hvac_spec();
        let overrides = json!({
            "Ideal HVAC": {
                "fraction_cooling_load_served": null
            }
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<IdealHvacConfig>("Ideal HVAC")
            .expect("the merged config decodes");

        assert_eq!(
            cfg.fraction_cooling_load_served, None,
            "the null unsets the channel it names"
        );
        assert_eq!(
            cfg.fraction_heating_load_served,
            Some(0.9),
            "an unset channel names no value: the resolution's heating value \
             must stand, not be removed as if the null set the other channel"
        );
    }

    /// A 24-hour constant daily profile, the shape the resolver stamps.
    fn constant_profile(value: f64) -> Value {
        Value::Array(vec![Value::from(value); 24])
    }

    #[test]
    fn constant_setpoint_override_removes_the_matching_schedule_source() {
        // The resolver's shape: the payload's setpoint block carries the
        // per-side sources the resolution stamped, and the constant
        // override lands beside them. The merge removes the shadowed
        // side's source, and only that side's.
        let mut spec = gas_furnace_spec();
        if let Some(typed) = spec.typed_config.as_mut()
            && let ConfigPayload::Typed { data, .. } = &mut typed.payload
        {
            let obj = data.as_object_mut().expect("furnace payload object");
            obj.insert(
                "setpoint".to_string(),
                json!({
                    "heating_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(20.0),
                        "weekend": constant_profile(20.0)
                    },
                    "cooling_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(25.5556),
                        "weekend": constant_profile(25.5556)
                    }
                }),
            );
        }
        let overrides = json!({
            "Gas Furnace": {
                "setpoint": {"heating_setpoint_c": 25.0}
            }
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("the merged config decodes");

        assert_eq!(cfg.setpoint.heating_setpoint_c, Some(25.0));
        assert!(
            cfg.setpoint.heating_setpoint_source.is_none(),
            "the constant shadows the heating source: it must be removed"
        );
        assert!(
            cfg.setpoint.cooling_setpoint_source.is_some(),
            "the cooling side's source stands: the override named the heating side only"
        );
    }

    #[test]
    fn constant_setpoint_override_from_the_wildcard_layer_shadows_too() {
        let mut spec = gas_furnace_spec();
        if let Some(typed) = spec.typed_config.as_mut()
            && let ConfigPayload::Typed { data, .. } = &mut typed.payload
        {
            let obj = data.as_object_mut().expect("furnace payload object");
            obj.insert(
                "setpoint".to_string(),
                json!({
                    "heating_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(20.0),
                        "weekend": constant_profile(20.0)
                    }
                }),
            );
        }
        let overrides = json!({
            "all": {"setpoint": {"cooling_setpoint_c": 26.0}}
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("the merged config decodes");

        assert_eq!(cfg.setpoint.cooling_setpoint_c, Some(26.0));
        assert!(cfg.setpoint.cooling_setpoint_source.is_none());
        assert!(cfg.setpoint.heating_setpoint_source.is_some());
    }

    #[test]
    fn a_null_constant_does_not_shadow_the_schedule_source() {
        // An explicit null unsets the constant; it does not set one, so
        // the resolution's source keeps governing.
        let mut spec = gas_furnace_spec();
        if let Some(typed) = spec.typed_config.as_mut()
            && let ConfigPayload::Typed { data, .. } = &mut typed.payload
        {
            let obj = data.as_object_mut().expect("furnace payload object");
            obj.insert(
                "setpoint".to_string(),
                json!({
                    "heating_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(20.0),
                        "weekend": constant_profile(20.0)
                    }
                }),
            );
        }
        let overrides = json!({
            "Gas Furnace": {"setpoint": {"heating_setpoint_c": null}}
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("the merged config decodes");

        assert_eq!(cfg.setpoint.heating_setpoint_c, None);
        assert!(cfg.setpoint.heating_setpoint_source.is_some());
    }

    /// The highest-precedence layer that names a side's constant decides
    /// it: the own layer lands after the wildcard, so an equipment-specific
    /// null replaces the wildcard's constant with no constant at all, and
    /// the resolution's schedule source must then stand. The shadow removal
    /// reads the layers, so it must apply the same precedence: a null must
    /// not let the wildcard's value remove the source the payload keeps.
    #[test]
    fn a_null_constant_in_the_own_layer_unsets_the_wildcards_and_keeps_the_source() {
        let mut spec = gas_furnace_spec();
        if let Some(typed) = spec.typed_config.as_mut()
            && let ConfigPayload::Typed { data, .. } = &mut typed.payload
        {
            let obj = data.as_object_mut().expect("furnace payload object");
            obj.insert(
                "setpoint".to_string(),
                json!({
                    "heating_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(20.0),
                        "weekend": constant_profile(20.0)
                    }
                }),
            );
        }
        let overrides = json!({
            "all": {"setpoint": {"heating_setpoint_c": 25.0}},
            "Gas Furnace": {"setpoint": {"heating_setpoint_c": null}}
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("the merged config decodes");

        assert_eq!(
            cfg.setpoint.heating_setpoint_c, None,
            "the own layer's null is the last word: no constant governs"
        );
        assert!(
            cfg.setpoint.heating_setpoint_source.is_some(),
            "no constant governs, so the resolution's schedule source must stand; \
             the wildcard's replaced 25.0 must not remove it"
        );
    }

    /// A setpoint-source override replaces the whole tagged value and clears
    /// stale resolver-seeded companion constants on overridden sides so
    /// `HvacEquipment::init` does not misclassify them as user-named deadband
    /// axes (including narrow-deadband bases), while preserving a constant
    /// explicitly supplied in the same override.
    #[test]
    fn a_setpoint_source_override_replaces_the_variant_whole() {
        let mut spec = gas_furnace_spec();
        if let Some(typed) = spec.typed_config.as_mut()
            && let ConfigPayload::Typed { data, .. } = &mut typed.payload
        {
            let obj = data.as_object_mut().expect("furnace payload object");
            // Resolver-seeded narrow-deadband constants beside daily profiles:
            // if left behind after replacing both sources with column_refs,
            // HvacEquipment::init would reject them as both-named constants.
            obj.insert(
                "setpoint".to_string(),
                json!({
                    "heating_setpoint_c": 20.0,
                    "heating_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(20.0),
                        "weekend": constant_profile(20.0),
                        "max_value": 1.0
                    },
                    "cooling_setpoint_c": 20.5,
                    "cooling_setpoint_source": {
                        "kind": "daily_profile",
                        "weekday": constant_profile(20.5),
                        "weekend": constant_profile(20.5),
                        "max_value": 1.0
                    }
                }),
            );
        }
        let overrides = json!({
            "Gas Furnace": {"setpoint": {
                "heating_setpoint_source": {
                    "kind": "column_ref",
                    "col_idx": 5,
                    "boundary": "Clamp"
                },
                "cooling_setpoint_source": {
                    "kind": "column_ref",
                    "col_idx": 6,
                    "boundary": "Clamp"
                }
            }}
        });

        let merged = merged_equipment_config(&spec, &overrides).expect("the override merges");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("the merged config decodes");
        assert_eq!(
            cfg.setpoint.heating_setpoint_source,
            Some(hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 5,
                boundary: hares_types::schedule::BoundaryPolicy::Clamp,
            }),
            "the override is the column_ref alone, with no profile fields left behind"
        );
        assert_eq!(
            cfg.setpoint.heating_setpoint_c, None,
            "the stale resolver-seeded heating constant must be cleared"
        );
        assert_eq!(
            cfg.setpoint.cooling_setpoint_c, None,
            "the stale resolver-seeded cooling constant must be cleared"
        );

        let registry = hares_equipment::EquipmentRegistry::new();
        let mut eq = registry
            .create("Gas Furnace", merged.clone())
            .expect("gas furnace constructs");
        let env = env_with_humidity_zone(1, 0.008);
        eq.init(&merged, &env)
            .expect("merged source-only override must initialize without stale deadband conflict");

        // An override that explicitly supplies the companion constant keeps it.
        let explicit_constant_override = json!({
            "Gas Furnace": {"setpoint": {
                "heating_setpoint_c": 21.0,
                "heating_setpoint_source": {
                    "kind": "column_ref",
                    "col_idx": 5,
                    "boundary": "Clamp"
                }
            }}
        });
        let merged_explicit = merged_equipment_config(&spec, &explicit_constant_override)
            .expect("override with explicit constant merges");
        let cfg_explicit = merged_explicit
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("merged explicit config decodes");
        assert_eq!(
            cfg_explicit.setpoint.heating_setpoint_c,
            Some(21.0),
            "an explicit companion constant in the same override must be preserved"
        );
    }

    #[test]
    fn spec_setpoint_source_override_replaces_the_variant_whole() {
        let mut spec = gas_furnace_spec();
        if let Some(typed) = spec.typed_config.as_mut()
            && let ConfigPayload::Typed { data, .. } = &mut typed.payload
        {
            data["setpoint"] = json!({
                "heating_setpoint_c": 20.0,
                "heating_setpoint_source": {
                    "kind": "daily_profile",
                    "weekday": constant_profile(20.0),
                    "weekend": constant_profile(20.0),
                    "max_value": 1.0
                },
                "cooling_setpoint_c": 20.5,
                "cooling_setpoint_source": {
                    "kind": "daily_profile",
                    "weekday": constant_profile(20.5),
                    "weekend": constant_profile(20.5),
                    "max_value": 1.0
                }
            });
        }
        spec.typed_overrides = serde_json::from_value(json!({
            "setpoint": {
                "heating_setpoint_source": {
                    "kind": "column_ref",
                    "col_idx": 5,
                    "boundary": "Clamp"
                },
                "cooling_setpoint_source": {
                    "kind": "column_ref",
                    "col_idx": 6,
                    "boundary": "Clamp"
                }
            }
        }))
        .expect("the spec override is an object");

        apply_spec_bag_to_typed_config(&mut spec).expect("the spec override merges");
        let merged = spec
            .typed_config
            .as_ref()
            .expect("the furnace keeps its typed config");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("the merged config decodes");
        assert_eq!(
            cfg.setpoint.heating_setpoint_source,
            Some(hares_types::ScheduleSourceConfig::ColumnRef {
                col_idx: 5,
                boundary: hares_types::schedule::BoundaryPolicy::Clamp,
            })
        );
        assert_eq!(
            cfg.setpoint.heating_setpoint_c, None,
            "the stale resolver-seeded heating constant must be cleared on spec bag merge"
        );
        assert_eq!(
            cfg.setpoint.cooling_setpoint_c, None,
            "the stale resolver-seeded cooling constant must be cleared on spec bag merge"
        );

        let registry = hares_equipment::EquipmentRegistry::new();
        let mut eq = registry
            .create("Gas Furnace", merged.clone())
            .expect("gas furnace constructs");
        let env = env_with_humidity_zone(1, 0.008);
        eq.init(merged, &env)
            .expect("spec-merged source-only override must initialize cleanly");
    }

    // ── the spec's parameter bag as an override layer on typed specs ────

    /// A typed spec whose bag mirrors the payload (the shape every
    /// `build_typed_spec` resolver produces), with one bag key changed the
    /// way a blueprint caller overrides a single field.
    fn pv_spec_with_bag_override(override_kw: f64) -> hares_input::EquipmentSpec {
        let typed_cfg = hares_equipment::PvConfig {
            equipment_id: None,
            zone_id: None,
            capacity_w: 5000.0,
            tilt_deg: Some(30.0),
            azimuth_deg: Some(180.0),
            mount_location: hares_equipment::PvMountLocation::Roof,
            attached_boundary_id: None,
            module_type: None,
            noct_c: None,
            array_type: None,
            system_losses_fraction: None,
            inverter_efficiency: None,
            inverter_capacity_w: None,
            inverter_capacity_va: None,
            power_factor: None,
            surface_resolution_deg: None,
            sam_lut_path: None,
            soiling: None,
            shading: None,
            arrays: None,
            der_1547: None,
            export_limit_w: None,
            iam: None,
            inverter_model: None,
            bifacial: None,
        };
        let mut parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable PV config")
            .as_object()
            .cloned()
            .expect("PV config object");
        parameters.insert("capacity_w".to_string(), json!(override_kw * 1000.0));
        let mut typed_overrides = serde_json::Map::new();
        typed_overrides.insert("capacity_w".to_string(), json!(override_kw * 1000.0));
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "PV".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            typed_overrides,
            zip_params: None,
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "PV".to_string(),
                    "PV".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn spec_parameter_override_on_typed_spec_reaches_the_typed_config() {
        let mut spec = pv_spec_with_bag_override(9.0);
        apply_spec_bag_to_typed_config(&mut spec).expect("the spec's overrides must land");
        let overrides = serde_json::Value::Object(serde_json::Map::new());

        let merged = merged_equipment_config(&spec, &overrides)
            .expect("the spec's own parameter override must merge cleanly");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("the merged payload must deserialize as PvConfig");

        assert!(
            (cfg.capacity_w - 9000.0).abs() < 1e-9,
            "an override the caller set on the spec must reach the typed \
             config instead of being dropped, got capacity_w {}",
            cfg.capacity_w
        );
    }

    #[test]
    fn spec_parameter_bag_in_agreement_with_typed_payload_merges_unchanged() {
        let mut spec = pv_spec_with_bag_override(5.0);
        apply_spec_bag_to_typed_config(&mut spec).expect("the spec's overrides must land");
        let overrides = serde_json::Value::Object(serde_json::Map::new());

        let merged = merged_equipment_config(&spec, &overrides)
            .expect("a mirror bag in agreement with the payload must merge cleanly");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("the merged payload must deserialize as PvConfig");

        assert!((cfg.capacity_w - 5000.0).abs() < 1e-9);
        assert!((cfg.tilt_deg.unwrap() - 30.0).abs() < 1e-12);
    }

    /// The bag-encoding disagreement case the Python builders write: the
    /// override carries the human fuel spelling ("natural gas", the same
    /// text the raw channel parses) while the typed payload carries the
    /// canonical serde form ("Gas"). The landing must translate the raw
    /// text into the canonical form, not reject the spec.
    #[test]
    fn spec_bag_raw_text_fuel_lands_the_canonical_form() {
        let typed_cfg: hares_equipment::GasWaterHeaterConfig = serde_json::from_value(json!({
            "fuel_type": "Gas",
            "tank_volume_m3": 0.3,
            "heating_capacity_w": 4000.0,
        }))
        .expect("minimal GasWaterHeaterConfig");
        let mut typed_overrides = serde_json::Map::new();
        typed_overrides.insert("fuel_type".to_string(), json!("natural gas"));
        let mut spec = hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Gas Water Heater".to_string(),
            fuel_type: FuelType::Gas,
            parameters: serde_json::to_value(&typed_cfg)
                .expect("serializable gas water heater config")
                .as_object()
                .cloned()
                .expect("gas water heater config object"),
            typed_overrides,
            zip_params: None,
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "Gas Water Heater".to_string(),
                    "Gas Water Heater".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };

        apply_spec_bag_to_typed_config(&mut spec).expect("the raw-text fuel must land normalized");

        let merged = merged_equipment_config(&spec, &Value::Object(Map::new()))
            .expect("the normalized payload must merge cleanly");
        let cfg = merged
            .require_typed::<hares_equipment::GasWaterHeaterConfig>("Gas Water Heater")
            .expect("the landed payload must deserialize");
        assert_eq!(
            cfg.fuel_type,
            FuelType::Gas,
            "the override's raw text must land as the canonical enum the payload's \
             deserializer reads"
        );
    }

    /// Same disagreement on a flattened config, where serde's path tracking
    /// cannot see the failing field: the raw-text backup fuel must still
    /// land in its canonical form.
    #[test]
    fn spec_bag_raw_text_backup_fuel_lands_canonical_on_the_flattened_config() {
        for (raw, canonical) in [
            ("natural gas", FuelType::Gas),
            ("gas", FuelType::Gas),
            ("electric", FuelType::Electric),
        ] {
            let mut spec = heat_pump_heater_spec_with_backup_fuel(FuelType::Gas);
            spec.typed_overrides
                .insert("backup_fuel".to_string(), json!(raw));

            apply_spec_bag_to_typed_config(&mut spec)
                .unwrap_or_else(|err| panic!("the raw text '{raw}' must land normalized: {err}"));

            let merged = merged_equipment_config(&spec, &Value::Object(Map::new()))
                .expect("the normalized payload must merge cleanly");
            let cfg = merged
                .require_typed::<hares_equipment::HeatPumpHeaterConfig>("ASHP Heater")
                .expect("the landed payload must deserialize");
            assert_eq!(
                cfg.common.backup_fuel,
                Some(canonical),
                "the bag's raw text '{raw}' must land as the canonical enum"
            );
        }
    }

    /// A bag value no parser can read is a build error naming the
    /// equipment, the field, and the offending value.
    #[test]
    fn spec_bag_unparseable_fuel_text_errors_naming_field_and_value() {
        let typed_cfg: hares_equipment::GasWaterHeaterConfig = serde_json::from_value(json!({
            "fuel_type": "Gas",
            "tank_volume_m3": 0.3,
            "heating_capacity_w": 4000.0,
        }))
        .expect("minimal GasWaterHeaterConfig");
        let mut typed_overrides = serde_json::to_value(&typed_cfg)
            .expect("serializable gas water heater config")
            .as_object()
            .cloned()
            .expect("gas water heater config object");
        typed_overrides.insert("fuel_type".to_string(), json!("ban gas"));
        let mut spec = hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: Some("Hot Water".to_string()),
            name: "Gas Water Heater".to_string(),
            fuel_type: FuelType::Gas,
            parameters: serde_json::to_value(&typed_cfg)
                .expect("serializable gas water heater config")
                .as_object()
                .cloned()
                .expect("gas water heater config object"),
            typed_overrides,
            zip_params: None,
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "Gas Water Heater".to_string(),
                    "Gas Water Heater".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };

        let err = apply_spec_bag_to_typed_config(&mut spec)
            .expect_err("a bag value the schema rejects must fail the landing");
        let msg = err.to_string();
        assert!(
            msg.contains("Hot Water"),
            "the error must name the equipment instance, got: {msg}"
        );
        assert!(
            msg.contains("'fuel_type'"),
            "the error must name the field, got: {msg}"
        );
        assert!(
            msg.contains("ban gas"),
            "the error must carry the offending value, got: {msg}"
        );
    }

    /// On a flattened config serde's path tracking reports no field, so the
    /// landing must name the field from the bag key it just landed.
    #[test]
    fn spec_bag_unparseable_fuel_on_flattened_config_names_the_bag_key() {
        let mut spec = heat_pump_heater_spec_with_backup_fuel(FuelType::Gas);
        spec.typed_overrides
            .insert("backup_fuel".to_string(), json!("ban gas"));

        let err = apply_spec_bag_to_typed_config(&mut spec)
            .expect_err("a bag value the schema rejects must fail the landing");
        let msg = err.to_string();
        assert!(
            msg.contains("'backup_fuel'"),
            "the flattened config's fieldless serde path must be replaced by \
             the bag key, got: {msg}"
        );
        assert!(
            msg.contains("ban gas"),
            "the error must carry the offending value, got: {msg}"
        );
    }

    /// A spec whose typed payload is the schema-valid JSON `data`, with one
    /// override on the dedicated override field.
    fn spec_with_payload(
        type_name: &str,
        data: serde_json::Value,
        field: &str,
        value: serde_json::Value,
    ) -> hares_input::EquipmentSpec {
        let mut typed_overrides = serde_json::Map::new();
        typed_overrides.insert(field.to_string(), value);
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: type_name.to_string(),
            fuel_type: FuelType::Electric,
            parameters: data.as_object().cloned().unwrap_or_default(),
            typed_overrides,
            zip_params: None,
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                type_name.to_string(),
                type_name.to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: type_name.to_string(),
                    version: 1,
                    data,
                },
            )),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn spec_bag_malformed_zone_id_preserves_the_received_value() {
        let mut spec = spec_with_payload(
            "Electric Baseboard",
            json!({"capacity_w": 1.0, "eir": 1.0}),
            "zone_id",
            json!([1]),
        );

        let err = apply_spec_bag_to_typed_config(&mut spec)
            .expect_err("a malformed zone id must fail the spec-parameter landing");
        let message = err.to_string();
        assert!(
            message.contains("Electric Baseboard")
                && message.contains("zone_id")
                && message.contains("'[1]'"),
            "the error must name the equipment, key, and received value, got: {message}"
        );
    }

    #[test]
    fn spec_bag_integral_float_zone_id_lands_as_the_same_zone() {
        let mut spec = spec_with_payload(
            "Electric Baseboard",
            json!({"capacity_w": 1.0, "eir": 1.0}),
            "zone_id",
            json!(1.0),
        );

        apply_spec_bag_to_typed_config(&mut spec)
            .expect("an integral JSON float zone is valid through the spec-parameter boundary");
        let cfg = spec
            .typed_config
            .as_ref()
            .expect("the baseboard keeps its typed config")
            .require_typed::<ElectricBaseboardConfig>("Electric Baseboard")
            .expect("the landed config decodes");
        assert_eq!(cfg.zone_id, Some(1));
    }

    /// Every registered config class takes an override of an unset
    /// optional field: the field is absent from the payload's serialized
    /// data (`skip_serializing_if`), and the schema still reads it. The
    /// pre-fix landing keyed off the payload's carried keys and dropped
    /// every one of these silently.
    #[test]
    fn an_override_of_an_unset_optional_lands_on_every_config_class() {
        let cases: Vec<(&str, &str, serde_json::Value, serde_json::Value)> = vec![
            (
                "Gas Furnace",
                "fan_power_w",
                json!({"afue": 1.0, "capacity_w": 1.0}),
                json!(350.0),
            ),
            (
                "Electric Furnace",
                "fan_power_w",
                json!({"capacity_w": 1.0, "eir": 1.0, "setpoint": {}}),
                json!(350.0),
            ),
            (
                "Gas Boiler",
                "fan_power_w",
                json!({"afue": 1.0, "capacity_w": 1.0}),
                json!(350.0),
            ),
            (
                "Electric Boiler",
                "fan_power_w",
                json!({"capacity_w": 1.0, "eir": 1.0}),
                json!(350.0),
            ),
            (
                "Electric Baseboard",
                "zone_id",
                json!({"capacity_w": 1.0, "eir": 1.0}),
                json!(1),
            ),
            ("Ideal HVAC", "shr", json!({}), json!(0.5)),
            (
                "Central AC",
                "fan_power_w",
                json!({"capacity_w": 1.0, "eir": 1.0}),
                json!(350.0),
            ),
            (
                "Room AC",
                "shr",
                json!({"capacity_w": 1.0, "eir": 1.0}),
                json!(0.5),
            ),
            ("Dehumidifier", "zone_id", json!({}), json!(1)),
            ("ASHP Heater", "backup_fuel", json!({}), json!("Gas")),
            ("ASHP Cooler", "zone_id", json!({}), json!(1)),
            (
                "Gas Water Heater",
                "ua_w_per_k",
                json!({"fuel_type": "Gas"}),
                json!(5.0),
            ),
            (
                "Electric Resistance Water Heater",
                "ua_w_per_k",
                json!({}),
                json!(5.0),
            ),
            (
                "Tankless Water Heater",
                "zone_id",
                json!({"fuel_type": "Gas"}),
                json!(1),
            ),
            ("Indirect Tank", "ua_w_per_k", json!({}), json!(5.0)),
            ("Heat Pump Water Heater", "cop", json!({}), json!(3.0)),
            ("PV", "noct_c", json!({"capacity_w": 1000.0}), json!(45.0)),
            (
                "Battery",
                "self_discharge_pct_per_day",
                json!({"capacity_j": 3600000.0, "max_charge_w": 1000.0, "max_discharge_w": 1000.0}),
                json!(0.1),
            ),
            (
                "EV",
                "charging_level",
                json!({"capacity_j": 3600000.0, "max_charging_power_w": 1000.0}),
                json!("L2"),
            ),
            (
                "Generator",
                "zone_id",
                json!({"rated_power_w": 1000.0}),
                json!(1),
            ),
            (
                "Ventilation Fan",
                "sensible_effectiveness",
                json!({"flow_rate_m3_s": 1.0}),
                json!(0.7),
            ),
        ];
        for (type_name, field, payload, value) in cases {
            let mut spec = spec_with_payload(type_name, payload, field, value.clone());
            apply_spec_bag_to_typed_config(&mut spec).unwrap_or_else(|err| {
                panic!("{type_name}: the unset optional '{field}' must land: {err}")
            });
            let hares_equipment::ConfigPayload::Typed { data, .. } =
                &spec.typed_config.as_ref().expect("typed").payload
            else {
                panic!("{type_name}: typed payload expected");
            };
            assert_eq!(
                data.get(field),
                Some(&value),
                "{type_name}: the override of the unset optional '{field}' must reach the payload"
            );
        }
    }

    /// A typo'd override key on a spec errors naming the equipment and the
    /// field: the dedicated override field has no machinery keys to hide
    /// behind, so the whole channel is strict (the acceptance test).
    #[test]
    fn a_typo_override_key_errors_naming_the_equipment_and_field() {
        let mut spec = spec_with_payload(
            "Gas Furnace",
            json!({"afue": 1.0, "capacity_w": 1.0}),
            "afuee",
            json!(0.96),
        );
        let err = apply_spec_bag_to_typed_config(&mut spec)
            .expect_err("a typo'd override key must fail the landing");
        let msg = err.to_string();
        assert!(
            msg.contains("Gas Furnace"),
            "the error must name the equipment, got: {msg}"
        );
        assert!(
            msg.contains("afuee"),
            "the error must name the field, got: {msg}"
        );
    }

    /// An ASHP heater spec whose payload carries the backup fuel, the shape
    /// the Python `ASHPHeater` builder produces for `autosize=False`.
    fn heat_pump_heater_spec_with_backup_fuel(fuel: FuelType) -> hares_input::EquipmentSpec {
        let typed_cfg = hares_equipment::HeatPumpHeaterConfig {
            common: hares_equipment::HeatPumpCommonConfig {
                design_airflow_m3_s: None,
                plf_cd: None,
                speed_control_mode: None,
                backup_fuel: Some(fuel),
                ..hares_equipment::HeatPumpCommonConfig::default()
            },
            ..hares_equipment::HeatPumpHeaterConfig::default()
        };
        let parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable heater config")
            .as_object()
            .cloned()
            .expect("heater config object");
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "ASHP Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "ASHP Heater".to_string(),
                    "ASHP Heater".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn heat_pump_heater_spec() -> hares_input::EquipmentSpec {
        let typed_cfg = hares_equipment::HeatPumpHeaterConfig::default();
        let parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable heater config")
            .as_object()
            .cloned()
            .expect("heater config object");
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "ASHP Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "ASHP Heater".to_string(),
                    "ASHP Heater".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn unknown_override_field_on_heat_pump_heater_errors_at_the_merge() {
        let spec = heat_pump_heater_spec();
        let overrides = json!({
            "ASHP Heater": {
                "backup_fuell": 1.0
            }
        });

        let err = merged_equipment_config(&spec, &overrides)
            .expect_err("the flattened heater config must reject unknown override keys");
        let msg = err.to_string();
        assert!(
            msg.contains("ASHP Heater"),
            "the error must name the equipment, got: {msg}"
        );
        assert!(
            msg.contains("backup_fuell"),
            "the error must name the unknown field, got: {msg}"
        );
    }

    fn dehumidifier_spec() -> hares_input::EquipmentSpec {
        let typed_cfg: hares_equipment::DehumidifierConfig =
            serde_json::from_value(json!({ "zone_id": 1 })).expect("minimal DehumidifierConfig");
        let parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable dehumidifier config")
            .as_object()
            .cloned()
            .expect("dehumidifier config object");
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Dehumidifier".to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(
                hares_equipment::EquipmentConfig::from_typed(
                    "Dehumidifier".to_string(),
                    "Dehumidifier".to_string(),
                    typed_cfg,
                )
                .unwrap(),
            ),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn invalid_override_value_errors_at_the_merge_call() {
        let spec = dehumidifier_spec();
        let overrides = json!({
            "Dehumidifier": {
                "capacity_liters_per_day": "lots"
            }
        });

        let err = merged_equipment_config(&spec, &overrides).expect_err(
            "a value the typed config's schema rejects must fail at the \
                         override application",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("Dehumidifier"),
            "the error must name the equipment, got: {msg}"
        );
        assert!(
            msg.contains("capacity_liters_per_day"),
            "the error must name the field, got: {msg}"
        );
    }

    #[test]
    fn dehumidifier_null_operating_limit_survives_the_override_merge() {
        let merged = merged_equipment_config(
            &dehumidifier_spec(),
            &json!({ "Dehumidifier": { "max_operating_temp_c": null } }),
        )
        .expect("an explicit null is a supported dehumidifier operating-limit state");
        let cfg: hares_equipment::DehumidifierConfig =
            merged.typed().expect("the merged config must deserialize");
        assert_eq!(cfg.max_operating_temp_c, Some(None));
        assert_eq!(
            cfg.min_operating_temp_c, None,
            "the untouched minimum must keep its omitted/default state"
        );
    }

    // ── setpoints_reconciled propagation through merged_equipment_config ─

    fn gas_furnace_spec_with_reconciliation(
        reconciliations: Vec<SetpointReconciliation>,
    ) -> hares_input::EquipmentSpec {
        let typed_cfg = GasFurnaceConfig {
            design_airflow_m3_s: None,
            equipment_id: Some(7),
            zone_id: Some(1),
            capacity_w: 12_000.0,
            afue: 0.82,
            fuel_type: FuelType::Gas,
            fraction_load_served: None,
            fan_power_w: Some(350.0),
            fan_power_w_per_m3_s: None,
            number_of_speeds: 1,
            stage_heating_capacities_w: None,
            stage_heating_eirs: None,
            setpoint: HvacSetpointConfig::default(),
            ducts: DuctConfig::default(),
        };
        let parameters = serde_json::to_value(&typed_cfg)
            .expect("serializable furnace config")
            .as_object()
            .cloned()
            .expect("furnace config object");
        let mut eq_cfg = hares_equipment::EquipmentConfig::from_typed(
            "Gas Furnace".to_string(),
            "Gas Furnace".to_string(),
            typed_cfg,
        )
        .unwrap();
        eq_cfg.setpoints_reconciled = Some(reconciliations);
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Gas Furnace".to_string(),
            fuel_type: FuelType::Gas,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(eq_cfg),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn merged_equipment_config_preserves_hvac_controller_sidecar() {
        let controller = hares_types::HvacControllerMetadata::new(
            hares_types::HvacControllerConnectivity::Smart {
                remote_dr_addressable: hares_types::RemoteDrAddressability::Addressable,
            },
            hares_types::HvacControllerWiring::LineVoltage,
        );
        let mut spec = gas_furnace_spec_with_reconciliation(Vec::new());
        spec.typed_config
            .as_mut()
            .expect("the spec carries a typed config")
            .hvac_controller = controller;

        let direct = equipment_config_from_spec(&spec).expect("spec conversion must succeed");
        assert_eq!(
            direct.hvac_controller, controller,
            "the typed spec conversion must carry the controller sidecar"
        );

        let merged =
            merged_equipment_config(&spec, &serde_json::Value::Object(serde_json::Map::new()))
                .expect("merge must succeed");
        assert_eq!(
            merged.hvac_controller, controller,
            "the override merge must carry the controller sidecar"
        );
        merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("typed payload must stay intact");
    }

    #[test]
    fn merged_equipment_config_preserves_setpoints_reconciled() {
        let reconciliations = vec![
            SetpointReconciliation {
                day: "weekday".to_string(),
                original_heating_c: [21.0; 24],
                original_cooling_c: [22.0; 24],
                adjusted_heating_c: [20.5; 24],
                adjusted_cooling_c: [22.5; 24],
            },
            SetpointReconciliation {
                day: "weekend".to_string(),
                original_heating_c: [20.0; 24],
                original_cooling_c: [23.0; 24],
                adjusted_heating_c: [20.5; 24],
                adjusted_cooling_c: [22.5; 24],
            },
        ];
        let spec = gas_furnace_spec_with_reconciliation(reconciliations);
        let overrides = serde_json::Value::Object(serde_json::Map::new());

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");

        let sr = merged.setpoints_reconciled.as_ref().expect(
            "setpoints_reconciled must propagate from typed config through merged_equipment_config",
        );
        assert_eq!(sr.len(), 2);
        assert_eq!(sr[0].day, "weekday");
        assert_eq!(
            sr[0].original_heating_c, [21.0; 24],
            "original heating setpoints must be preserved"
        );
        assert_eq!(sr[1].day, "weekend");
        assert_eq!(
            sr[1].adjusted_cooling_c, [22.5; 24],
            "adjusted cooling setpoints must be preserved"
        );
    }

    /// The merge-time scan fires on a knowable surviving schedule whose
    /// coldest step sits below the constant the config names, and stays
    /// silent on the kinds whose values the config does not carry.
    #[test]
    fn cross_tier_scan_names_both_values_and_skips_unreadable_kinds() {
        use hares_types::ScheduleSourceConfig;
        use hares_types::schedule::BoundaryPolicy;

        let base_cfg = gas_furnace_spec()
            .typed_config
            .expect("the spec carries its typed config")
            .typed::<GasFurnaceConfig>()
            .expect("the furnace's typed config reads");
        let source_config = |cooling_source: ScheduleSourceConfig| {
            let typed_cfg = GasFurnaceConfig {
                design_airflow_m3_s: None,
                setpoint: HvacSetpointConfig {
                    heating_setpoint_c: Some(26.0),
                    cooling_setpoint_source: Some(cooling_source),
                    ..HvacSetpointConfig::default()
                },
                ..base_cfg.clone()
            };
            hares_equipment::EquipmentConfig::from_typed(
                "Gas Furnace".to_string(),
                "Gas Furnace".to_string(),
                typed_cfg,
            )
            .unwrap()
        };

        // A daily profile whose coldest step (18 C) sits below the 26 C
        // constant: the warning names the equipment and both values.
        let profile = source_config(ScheduleSourceConfig::DailyProfile {
            weekday: [18.0; 24],
            weekend: [18.0; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
        let warnings = super::cross_tier_setpoint_warnings("Gas Furnace", &profile);
        assert_eq!(warnings.len(), 1, "the profile's crossing warns");
        assert_eq!(warnings[0].source.as_ref(), "Gas Furnace");
        assert!(
            warnings[0].message.contains("26") && warnings[0].message.contains("18"),
            "the warning names both values: {}",
            warnings[0].message
        );

        // A schedule-file column's values the config does not carry: the
        // scan is silent, the runtime count is the guard.
        let column = source_config(ScheduleSourceConfig::ColumnRef {
            col_idx: 7,
            boundary: BoundaryPolicy::Clamp,
        });
        assert!(super::cross_tier_setpoint_warnings("Gas Furnace", &column).is_empty());

        // A surviving schedule whose every step is above the constant does
        // not warn.
        let high = source_config(ScheduleSourceConfig::DailyProfile {
            weekday: [28.0; 24],
            weekend: [28.0; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        });
        assert!(super::cross_tier_setpoint_warnings("Gas Furnace", &high).is_empty());
    }

    /// A `null` setpoint constant and a `null` setpoint source are ignored by
    /// the cross-tier scan exactly like absent keys: they name no value, so no
    /// crossing warning fires.
    #[test]
    fn cross_tier_scan_ignores_null_constant_and_null_source() {
        let typed_config = |setpoint: serde_json::Value| {
            hares_equipment::EquipmentConfig::with_payload(
                "Gas Furnace".to_string(),
                "Gas Furnace".to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: "Gas Furnace".to_string(),
                    version: 1,
                    data: serde_json::json!({ "setpoint": setpoint }),
                },
            )
        };

        // A null heating constant beside a schedule whose coldest step sits
        // below it names no constant, so nothing crosses.
        let null_constant = typed_config(serde_json::json!({
            "heating_setpoint_c": null,
            "cooling_setpoint_source": {
                "kind": "daily_profile",
                "weekday": vec![18.0; 24],
                "weekend": vec![18.0; 24],
            }
        }));
        assert!(
            super::cross_tier_setpoint_warnings("Gas Furnace", &null_constant).is_empty(),
            "a null constant names no value"
        );

        // A null cooling source beside a heating constant names no schedule,
        // so its unreadable steps cannot cross.
        let null_source = typed_config(serde_json::json!({
            "heating_setpoint_c": 26.0,
            "cooling_setpoint_source": null,
        }));
        assert!(
            super::cross_tier_setpoint_warnings("Gas Furnace", &null_source).is_empty(),
            "a null source names no schedule"
        );
    }

    /// A resolver-seeded `*_setpoint_c` beside the axis's own active
    /// `*_setpoint_source` is not a user-named constant: the source is the
    /// surviving tier, so the pair scan reads it directly and the seeded
    /// constant never fires a false crossing. On the fleet this was a
    /// construction warning on every resolved HPXML profile.
    #[test]
    fn cross_tier_scan_ignores_resolver_seeded_constant_beside_its_source() {
        use hares_types::ScheduleSourceConfig;

        let base_cfg = gas_furnace_spec()
            .typed_config
            .expect("the spec carries its typed config")
            .typed::<GasFurnaceConfig>()
            .expect("the furnace's typed config reads");
        let profile = |value: f64| ScheduleSourceConfig::DailyProfile {
            weekday: [value; 24],
            weekend: [value; 24],
            month_multipliers: [1.0; 12],
            max_value: 1.0,
        };
        // The resolver stamps both the constant and the source: heating is
        // seeded at 26 C and the surviving cooling schedule's coldest step is
        // 18 C, a crossing the scan must not attribute to the constant.
        let seeded = GasFurnaceConfig {
            design_airflow_m3_s: None,
            setpoint: HvacSetpointConfig {
                heating_setpoint_c: Some(26.0),
                heating_setpoint_source: Some(profile(26.0)),
                cooling_setpoint_source: Some(profile(18.0)),
                ..HvacSetpointConfig::default()
            },
            ..base_cfg.clone()
        };
        let cfg = hares_equipment::EquipmentConfig::from_typed(
            "Gas Furnace".to_string(),
            "Gas Furnace".to_string(),
            seeded,
        )
        .unwrap();
        assert!(
            super::cross_tier_setpoint_warnings("Gas Furnace", &cfg).is_empty(),
            "a resolver-seeded constant beside its active source is not a named constant"
        );
    }

    #[test]
    fn merged_equipment_config_preserves_setpoints_reconciled_none() {
        // Use the existing spec helper which has setpoints_reconciled = None.
        let spec = gas_furnace_spec();
        let overrides = serde_json::Value::Object(serde_json::Map::new());

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");

        assert!(
            merged.setpoints_reconciled.is_none(),
            "setpoints_reconciled must be None when typed config has None"
        );
    }

    // ── ZIP sidecar plumbing (config root fix) ─────────────────────────

    /// Regression: typed specs previously DROPPED `EquipmentSpec::zip_params`
    /// — the typed early-return in `equipment_config_from_spec` and the typed
    /// branch of `merged_equipment_config` never copied it, so typed HVAC/WH
    /// equipment never received ZIP/PF parameters (only the raw branch
    /// injected `zip_*` keys).
    #[test]
    fn regression_typed_spec_zip_params_reach_equipment_config_sidecar() {
        let mut spec = gas_furnace_spec();
        let zip = hares_physics::zip::zip_defaults_for_class("Gas Furnace").expect("class row");
        spec.zip_params = Some(zip);

        let cfg = equipment_config_from_spec(&spec).expect("spec conversion must succeed");
        assert_eq!(
            cfg.zip,
            Some(zip),
            "typed early-return must carry zip_params into the sidecar"
        );

        let merged =
            merged_equipment_config(&spec, &serde_json::Value::Object(serde_json::Map::new()))
                .expect("merge must succeed");
        assert_eq!(
            merged.zip,
            Some(zip),
            "typed merged branch must carry zip_params into the sidecar"
        );
        // The sidecar travels outside the #[serde(deny_unknown_fields)]
        // payload, which must still deserialize cleanly.
        merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("typed payload must stay intact");
    }

    #[test]
    fn zip_override_beats_defaults_for_typed_equipment_field_wise() {
        let mut spec = gas_furnace_spec();
        let base = hares_physics::zip::zip_defaults_for_class("Gas Furnace").expect("class row");
        spec.zip_params = Some(base);
        let overrides = json!({"Gas Furnace": {"zip": {"pf": 0.9}}});

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let zip = merged.zip.expect("zip sidecar must be populated");
        assert_eq!(zip.pf, 0.9, "override must beat the toml default");
        // Partial-field merge: every other field inherited from the base.
        assert_eq!((zip.zp, zip.ip, zip.pp), (base.zp, base.ip, base.pp));
        assert_eq!((zip.zq, zip.iq, zip.pq), (base.zq, base.iq, base.pq));
        assert_eq!(zip.v0, base.v0);
        // The reserved "zip" key must be peeled before typed
        // deserialization so deny_unknown_fields never sees it.
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("\"zip\" override must not reach the typed payload");
        assert!((cfg.afue - 0.82).abs() < 1e-12);
    }

    /// An unknown key in the reserved `"zip"` override object is a hard
    /// configuration error at build time (deny_unknown_fields ethos), not a
    /// silently dropped warning.
    #[test]
    fn zip_override_unknown_key_is_hard_error() {
        let spec = gas_furnace_spec();
        let overrides = json!({"Gas Furnace": {"zip": {"fp": 0.9}}});

        let err = merged_equipment_config(&spec, &overrides)
            .expect_err("unknown \"zip\" override key must fail the build");
        let msg = err.to_string();
        assert!(msg.contains("Gas Furnace"), "missing equipment name: {msg}");
        assert!(msg.contains("fp"), "missing offending key: {msg}");
        assert!(
            msg.contains("zp, ip, pp, zq, iq, pq, pf, v0"),
            "must list the valid keys: {msg}"
        );
    }

    /// A non-numeric value in the `"zip"` override object is a hard
    /// configuration error at build time.
    #[test]
    fn zip_override_non_numeric_value_is_hard_error() {
        let spec = gas_furnace_spec();
        let overrides = json!({"Gas Furnace": {"zip": {"pf": "high"}}});

        let err = merged_equipment_config(&spec, &overrides)
            .expect_err("non-numeric \"zip\" override value must fail the build");
        let msg = err.to_string();
        assert!(msg.contains("Gas Furnace"), "missing equipment name: {msg}");
        assert!(msg.contains("non-numeric"), "missing reason: {msg}");
        assert!(msg.contains("pf"), "missing offending key: {msg}");
    }

    /// A non-object `"zip"` override value is a hard configuration error.
    #[test]
    fn zip_override_non_object_is_hard_error() {
        let spec = gas_furnace_spec();
        let overrides = json!({"Gas Furnace": {"zip": 0.9}});

        let err = merged_equipment_config(&spec, &overrides)
            .expect_err("non-object \"zip\" override must fail the build");
        let msg = err.to_string();
        assert!(msg.contains("must be an object"), "missing reason: {msg}");
    }

    /// The hard error also applies on the raw-equipment merge path.
    #[test]
    fn zip_override_unknown_key_is_hard_error_for_raw_equipment() {
        let spec = raw_ashp_spec();
        let overrides = json!({"ASHP Heater": {"zip": {"power_factor": 0.9}}});

        let err = merged_equipment_config(&spec, &overrides)
            .expect_err("unknown \"zip\" override key must fail the raw build too");
        let msg = err.to_string();
        assert!(msg.contains("power_factor"), "missing offending key: {msg}");
    }

    #[test]
    fn zip_override_without_spec_zip_params_merges_over_class_defaults() {
        // gas_furnace_spec() has zip_params: None; the override should merge
        // over the class-table defaults for "Gas Furnace" (blower fan row).
        let spec = gas_furnace_spec();
        let class_row =
            hares_physics::zip::zip_defaults_for_class("Gas Furnace").expect("class row");
        let overrides = json!({"Gas Furnace": {"zip": {"pf": 0.9}}});

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        let zip = merged.zip.expect("zip sidecar must be populated");
        assert_eq!(zip.pf, 0.9);
        assert_eq!(
            (zip.zq, zip.iq, zip.pq),
            (class_row.zq, class_row.iq, class_row.pq),
            "unset fields must inherit the class-table defaults"
        );
    }

    fn raw_ashp_spec() -> hares_input::EquipmentSpec {
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "ASHP Heater".to_string(),
            fuel_type: FuelType::Electric,
            parameters: serde_json::Map::new(),
            zip_params: hares_physics::zip::zip_defaults_for_class("ASHP Heater"),
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    #[test]
    fn zip_override_beats_defaults_for_raw_equipment_field_wise() {
        let spec = raw_ashp_spec();
        let base = spec.zip_params.expect("toml base");
        let overrides = json!({"ASHP Heater": {"zip": {"pf": 0.9}}});

        let merged = merged_equipment_config(&spec, &overrides).expect("merge must succeed");
        // Sidecar carries the merged value.
        let zip = merged.zip.expect("zip sidecar must be populated");
        assert_eq!(zip.pf, 0.9, "override must beat the toml default");
        assert_eq!((zip.zq, zip.iq, zip.pq), (base.zq, base.iq, base.pq));
        // The reserved "zip" key must not leak into the raw parameter map.
        assert!(
            !raw_keys(&merged).iter().any(|key| *key == "zip"),
            "reserved \"zip\" key must be peeled from raw parameters"
        );
        // End-to-end through the resolver.
        let resolved = hares_equipment::resolve_zip(&merged);
        assert_eq!(resolved.pf, 0.9);
        assert_eq!(resolved.zq, base.zq);
    }

    /// Raw equipment receive ZIP exclusively through the sidecar — the
    /// legacy raw `zip_*` config-key injection is gone.
    #[test]
    fn raw_equipment_gets_zip_through_sidecar_only() {
        let spec = raw_ashp_spec();
        let base = spec.zip_params.expect("toml base");

        let cfg = equipment_config_from_spec(&spec).expect("spec conversion must succeed");
        // The sidecar is the single ZIP channel.
        assert_eq!(cfg.zip, Some(base));
        assert_eq!(hares_equipment::resolve_zip(&cfg).zip, base);
        // No legacy zip_* keys anywhere in the raw payload.
        let keys = raw_keys(&cfg);
        assert!(
            keys.iter().all(|k| !k.starts_with("zip")),
            "raw payload must carry no zip_* keys, got: {keys:?}"
        );
    }

    // ── apply_humidity_update_to_zones telemetry tests ──────────────────

    fn env_with_humidity_zone(zone_id: u16, humidity_ratio: f64) -> hares_types::EnvironmentState {
        use chrono::{FixedOffset, TimeZone};
        use hares_types::{
            ElectricalSummary, GridState, PriceSignal, SurfaceIrradiance, WeatherState, ZoneState,
        };
        hares_types::EnvironmentState {
            ambient_other_space_c: hares_types::AmbientOtherSpaceTemps::default(),
            zones: vec![ZoneState {
                id: hares_types::ZoneId(zone_id),
                temperature_c: 22.0,
                humidity_ratio,
                volume_m3: 200.0,
            }],
            weather: WeatherState {
                outdoor_temp_c: 10.0,
                outdoor_humidity_ratio: 0.005,
                wind_speed_m_s: 2.0,
                wind_dir_deg: 180.0,
                ground_temp_c: 10.0,
                sky_temp_c: 5.0,
                pressure_kpa: 101.325,
                solar_irradiance: vec![SurfaceIrradiance {
                    surface_id: 1,
                    direct_w_m2: 0.0,
                    diffuse_w_m2: 0.0,
                    reflected_w_m2: 0.0,
                    angle_of_incidence_rad: 0.0,
                }],
                outdoor_wet_bulb_c: 0.0,
                outdoor_enthalpy_j_kg: 0.0,
                ghi_w_m2: 0.0,
                dni_w_m2: 0.0,
                dhi_w_m2: 0.0,
                solar_altitude_deg: 0.0,
                solar_azimuth_deg: 180.0,
                mains_temp_c: 15.0,
                rainfall_m: 0.0,
                ground_albedo: 0.2,
                ground_t_mean_c: 10.0,
                ground_t_amplitude_c: 0.0,
                ground_phase_day: 35.0,
                day_of_year: 1.0,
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
            equipment_core: Default::default(),
            dst_offset_secs: 0,
            current_time: FixedOffset::east_opt(0)
                .unwrap()
                .with_ymd_and_hms(2026, 3, 18, 12, 0, 0)
                .single()
                .expect("valid time"),
            time_res: chrono::Duration::seconds(60),
            price_signal: PriceSignal::default(),
            electrical: ElectricalSummary::default(),
        }
    }

    #[test]
    fn humidity_update_emits_semi_implicit_alpha_to_telemetry() {
        let zone_id: u16 = 1;
        let alpha = 0.333;
        let mut env = env_with_humidity_zone(zone_id, 0.008);
        let update = humidity_update(&[(zone_id, alpha)]);

        super::apply_humidity_update_to_zones(
            &mut env,
            &update,
            &mut String::new(),
            &mut super::ZoneAlphaTelemetryCaches::default(),
        );

        assert_eq!(
            env.zones[0].humidity_ratio, 0.009,
            "the payload's humidity ratio must reach the addressed zone"
        );
        let telem = env
            .equipment_telemetry
            .get(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
            .expect("HumiditySolver entry must exist in equipment_telemetry");
        let expected_key = format!(
            "{}_zone_{}",
            hares_types::telemetry_keys::HUMIDITY_SEMI_IMPLICIT_ALPHA,
            zone_id
        );
        let actual_alpha = telem.get(&expected_key).unwrap_or_else(|| {
            panic!("key '{expected_key}' must be present in HumiditySolver telemetry")
        });
        assert!(
            (actual_alpha - alpha).abs() < 1e-12,
            "alpha: expected {alpha}, got {actual_alpha}"
        );
    }

    #[test]
    fn humidity_update_emits_zero_alpha_when_no_infiltration() {
        let zone_id: u16 = 1;
        let mut env = env_with_humidity_zone(zone_id, 0.008);
        let update = humidity_update(&[(zone_id, 0.0)]);

        super::apply_humidity_update_to_zones(
            &mut env,
            &update,
            &mut String::new(),
            &mut super::ZoneAlphaTelemetryCaches::default(),
        );

        let telem = env
            .equipment_telemetry
            .get(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
            .expect("HumiditySolver entry must exist in equipment_telemetry");
        let expected_key = format!(
            "{}_zone_{}",
            hares_types::telemetry_keys::HUMIDITY_SEMI_IMPLICIT_ALPHA,
            zone_id
        );
        let actual_alpha = telem.get(&expected_key).unwrap_or_else(|| {
            panic!("key '{expected_key}' must be present in HumiditySolver telemetry")
        });
        assert!(
            actual_alpha.abs() < 1e-12,
            "alpha must be 0.0 when no infiltration, got {actual_alpha}"
        );
    }

    #[test]
    fn humidity_update_preserves_existing_humiditysolver_telemetry() {
        let zone_id: u16 = 1;
        let mut env = env_with_humidity_zone(zone_id, 0.008);
        let mut existing = hares_types::Telemetry::new();
        existing.insert("humidity_semi_implicit_alpha_zone_1".to_string(), 0.1);
        env.equipment_telemetry.insert(
            hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY.to_string(),
            existing,
        );

        let alpha = 0.5;
        let update = humidity_update(&[(zone_id, alpha)]);

        super::apply_humidity_update_to_zones(
            &mut env,
            &update,
            &mut String::new(),
            &mut super::ZoneAlphaTelemetryCaches::default(),
        );

        let telem = env
            .equipment_telemetry
            .get(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
            .unwrap();
        let updated_alpha = telem
            .get("humidity_semi_implicit_alpha_zone_1")
            .expect("existing key must still be present");
        assert!(
            (updated_alpha - alpha).abs() < 1e-12,
            "alpha should be updated from 0.1 to {alpha}, got {updated_alpha}"
        );
    }

    fn alpha_key(zone_id: u16) -> String {
        format!(
            "{}_zone_{zone_id}",
            hares_types::telemetry_keys::HUMIDITY_SEMI_IMPLICIT_ALPHA
        )
    }

    /// A humidity payload with one 5-float chunk per `(zone_id, alpha)`.
    fn humidity_update(zone_alphas: &[(u16, f64)]) -> hares_types::DomainUpdate {
        let mut payload =
            Vec::with_capacity(zone_alphas.len() * hares_envelope::HUMIDITY_PAYLOAD_STRIDE);
        for &(zone_id, alpha) in zone_alphas {
            // [zone_id, w_new, alpha, condensation_mass_kg,
            // condensation_occurred_flag]
            payload.extend_from_slice(&[f64::from(zone_id), 0.009, alpha, 0.0, 0.0]);
        }
        hares_types::DomainUpdate {
            domain_id: hares_types::HUMIDITY,
            zone_temperatures_c: Vec::new(),
            custom_payload: Some(payload),
            interzone_exchanges: Vec::new(),
        }
    }

    fn alpha_telemetry(env: &hares_types::EnvironmentState) -> &hares_types::Telemetry {
        env.equipment_telemetry
            .get(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
            .expect("the humidity solver telemetry entry exists")
    }

    /// The steady-state write resolves its slot from the aligned cache: the
    /// second update lands under the zone's key without reformatting that
    /// key into the caller's scratch.
    #[test]
    fn humidity_alpha_steady_state_reuses_cache_without_formatting() {
        let zone_id: u16 = 1;
        let mut env = env_with_humidity_zone(zone_id, 0.008);
        let mut caches = super::ZoneAlphaTelemetryCaches::default();
        let key = alpha_key(zone_id);
        let mut key_scratch = String::new();

        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(zone_id, 0.25)]),
            &mut key_scratch,
            &mut caches,
        );
        assert_eq!(alpha_telemetry(&env).get(&key), Some(0.25));

        key_scratch.replace_range(.., "a cache hit must leave this scratch untouched");
        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(zone_id, 0.5)]),
            &mut key_scratch,
            &mut caches,
        );
        assert_eq!(alpha_telemetry(&env).get(&key), Some(0.5));
        assert_eq!(key_scratch, "a cache hit must leave this scratch untouched");
    }

    /// A structural change to the alpha map (a withdrawn channel plus an
    /// unrelated registration) invalidates the caches by generation; the
    /// next update refreshes them, re-registering the withdrawn channel.
    #[test]
    fn humidity_alpha_cache_refreshes_after_a_schema_change() {
        let zone_id: u16 = 1;
        let mut env = env_with_humidity_zone(zone_id, 0.008);
        let mut caches = super::ZoneAlphaTelemetryCaches::default();
        let key = alpha_key(zone_id);

        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(zone_id, 0.25)]),
            &mut String::new(),
            &mut caches,
        );

        let telem = env
            .equipment_telemetry
            .get_mut(hares_types::telemetry_keys::HUMIDITY_SOLVER_TELEMETRY_KEY)
            .expect("the alpha map exists after the first update");
        telem.unregister(&key);
        telem.insert("unrelated_channel", 1.0);

        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(zone_id, 0.75)]),
            &mut String::new(),
            &mut caches,
        );

        let telem = alpha_telemetry(&env);
        assert_eq!(
            telem.get(&key),
            Some(0.75),
            "the refreshed cache writes the right slot"
        );
        assert_eq!(telem.get("unrelated_channel"), Some(1.0));
    }

    /// The per-zone caches are keyed by zone id, so a reordered zone list
    /// (a checkpoint restore) cannot write one zone's alpha into another
    /// zone's slot.
    #[test]
    fn humidity_alpha_cache_tracks_a_reordered_zone_list() {
        let mut env = env_with_humidity_zone(1, 0.008);
        let second_zone = hares_types::ZoneState {
            id: hares_types::ZoneId(2),
            ..env.zones[0].clone()
        };
        env.zones.push(second_zone);
        let mut caches = super::ZoneAlphaTelemetryCaches::default();

        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(1, 0.1), (2, 0.2)]),
            &mut String::new(),
            &mut caches,
        );
        assert_eq!(alpha_telemetry(&env).get(&alpha_key(1)), Some(0.1));
        assert_eq!(alpha_telemetry(&env).get(&alpha_key(2)), Some(0.2));

        // The zone list is rebuilt in a different order, as a checkpoint
        // restore can. The caches must follow the ids, not the positions.
        env.zones.swap(0, 1);
        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(1, 0.3), (2, 0.4)]),
            &mut String::new(),
            &mut caches,
        );
        assert_eq!(alpha_telemetry(&env).get(&alpha_key(1)), Some(0.3));
        assert_eq!(alpha_telemetry(&env).get(&alpha_key(2)), Some(0.4));
    }

    /// A non-finite alpha is rejected and latched exactly as the previous
    /// `set_or_register` path rejected it: the map keeps the previous value
    /// and the first bad write is the latch.
    #[test]
    fn humidity_alpha_non_finite_value_latches_and_leaves_the_map_untouched() {
        let zone_id: u16 = 1;
        let mut env = env_with_humidity_zone(zone_id, 0.008);
        let mut caches = super::ZoneAlphaTelemetryCaches::default();
        let key = alpha_key(zone_id);

        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(zone_id, 0.4)]),
            &mut String::new(),
            &mut caches,
        );
        super::apply_humidity_update_to_zones(
            &mut env,
            &humidity_update(&[(zone_id, f64::NAN)]),
            &mut String::new(),
            &mut caches,
        );

        let telem = alpha_telemetry(&env);
        assert_eq!(
            telem.get(&key),
            Some(0.4),
            "the rejected write leaves the previous value"
        );
        assert_eq!(
            telem
                .non_finite_latch()
                .map(|(latched, _)| latched.as_str()),
            Some(key.as_str()),
            "the first non-finite write is latched under its key"
        );
    }

    // -- slab Kiva integration tests ------------------------------------

    fn slab_boundary(perimeter_m: Option<f64>, insulation_r: Option<f64>) -> Boundary {
        Boundary {
            exterior_override: None,
            id: "slab-1".to_string(),
            boundary_type: BoundaryType::Slab,
            area_m2: 100.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Ground,
            material_layers: Vec::new(),
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(180.0),
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m,
            perimeter_insulation_r_m2_k_w: insulation_r,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    /// Only boundaries whose HPXML element carries a material read it: an
    /// outdoor door, floor or window has none to read and takes OS-HPXML's
    /// Rough or glass's Very Smooth with no warning. A wall, rim joist,
    /// roof or foundation wall reads its own element, and one that names
    /// none takes OS-HPXML's default material with a warning naming the
    /// boundary. An outdoor wall's unknown material is an error naming it.
    #[test]
    fn only_material_bearing_boundaries_read_their_material() {
        use hares_physics::film_coefficients::{SurfaceRoughness, ZoneLabel};
        let outdoor = |boundary_type: BoundaryType, finish: Option<&str>| Boundary {
            exterior_override: None,
            id: "b-1".to_string(),
            boundary_type,
            exterior: hares_types::ZoneRef::Outdoor,
            finish_type: finish.map(str::to_string),
            ..slab_boundary(None, None)
        };
        for (boundary_type, finish, class, warns) in [
            (
                BoundaryType::Door,
                Some("diamond plate"),
                SurfaceRoughness::Rough,
                false,
            ),
            (
                BoundaryType::Floor,
                Some("diamond plate"),
                SurfaceRoughness::Rough,
                false,
            ),
            (
                BoundaryType::Window,
                Some("diamond plate"),
                SurfaceRoughness::VerySmooth,
                false,
            ),
            (
                BoundaryType::Skylight,
                None,
                SurfaceRoughness::VerySmooth,
                false,
            ),
            (
                BoundaryType::Roof,
                Some("asphalt or fiberglass shingles"),
                SurfaceRoughness::VeryRough,
                false,
            ),
            (BoundaryType::Roof, None, SurfaceRoughness::VeryRough, true),
            (
                BoundaryType::Wall,
                Some("vinyl siding"),
                SurfaceRoughness::Smooth,
                false,
            ),
            (BoundaryType::Wall, None, SurfaceRoughness::Rough, true),
            (BoundaryType::RimJoist, None, SurfaceRoughness::Rough, true),
            (
                BoundaryType::FoundationWall,
                Some("double brick"),
                SurfaceRoughness::MediumRough,
                false,
            ),
            (
                BoundaryType::FoundationWall,
                None,
                SurfaceRoughness::MediumRough,
                true,
            ),
        ] {
            let (got, warning) = super::boundary_outside_roughness(
                &outdoor(boundary_type.clone(), finish),
                ZoneLabel::Outdoor,
            )
            .unwrap();
            assert_eq!(got, class, "{boundary_type:?} {finish:?}");
            assert_eq!(warning.is_some(), warns, "{boundary_type:?} {finish:?}");
            if let Some(warning) = warning {
                assert!(warning.contains("b-1"), "{warning}");
            }
        }
        let err = super::boundary_outside_roughness(
            &outdoor(BoundaryType::Wall, Some("diamond plate")),
            ZoneLabel::Outdoor,
        )
        .expect_err("an unknown wall material must fail");
        assert!(err.to_string().contains("b-1"), "{err}");
        let err = super::boundary_outside_roughness(
            &outdoor(BoundaryType::Other("Canopy".into()), None),
            ZoneLabel::Outdoor,
        )
        .expect_err("an unrecognised outdoor boundary type must fail");
        assert!(err.to_string().contains("Canopy"), "{err}");
    }

    /// A programmatic slab boundary without perimeter derives
    /// P ~= 4 * sqrt(area) and builds its Kiva domain with that exposed
    /// perimeter and the real concrete capacitor layer alone.
    #[test]
    fn slab_kiva_derives_perimeter_from_area() {
        let building = hares_input::Building {
            boundaries: vec![slab_boundary(None, None)],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let conversion = crate::dwelling::convert_building_boundaries(
            &building,
            1,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the synthetic slab converts");
        let slab_input = &conversion.inputs[0];
        assert_eq!(slab_input.precomputed_rc.len(), 1);
        assert!(slab_input.precomputed_rc[0].capacitance_kj_m2_k > 0.0);
        assert_eq!(slab_input.r_film_exterior_m2_k_w, 0.0);
        assert!(slab_input.reported_r_total_m2_k_w.is_none());
        assert_eq!(conversion.ground_domains.len(), 1);
        let domain = &conversion.ground_domains[0].domain;
        assert_eq!(domain.area_m2, 100.0);
        assert_eq!(domain.exposed_perimeter_m, 4.0 * 100.0_f64.sqrt());
        assert_eq!(domain.below_grade_depth_m, 0.0);
    }

    /// A slab boundary with explicit perimeter builds its Kiva domain at
    /// that perimeter.
    #[test]
    fn slab_kiva_uses_explicit_perimeter() {
        let perimeter_m = 30.0;
        let building = hares_input::Building {
            boundaries: vec![slab_boundary(Some(perimeter_m), None)],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let conversion = crate::dwelling::convert_building_boundaries(
            &building,
            1,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("the synthetic slab converts");

        assert_eq!(conversion.inputs.len(), 1);
        assert_eq!(conversion.inputs[0].r_film_exterior_m2_k_w, 0.0);
        assert_eq!(conversion.ground_domains.len(), 1);
        assert_eq!(
            conversion.ground_domains[0].domain.exposed_perimeter_m,
            perimeter_m
        );
        assert_eq!(conversion.ground_domains[0].domain.area_m2, 100.0);
    }

    /// Programmatic whole-slab perimeter insulation enters the slab RC stack
    /// as a massless exterior layer and increases the layer resistance.
    #[test]
    fn slab_insulation_increases_resistance() {
        let perimeter_m = 30.0;
        let zone = || Zone {
            key: hares_types::ZoneKey::from("conditioned"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(100.0),
            volume_m3: Some(250.0),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        };

        let building_unins = hares_input::Building {
            boundaries: vec![slab_boundary(Some(perimeter_m), None)],
            ..minimal_building(vec![zone()], Vec::new())
        };
        let building_r5 = hares_input::Building {
            boundaries: vec![slab_boundary(
                Some(perimeter_m),
                Some(0.88), // R-5 perimeter insulation (SI)
            )],
            ..minimal_building(vec![zone()], Vec::new())
        };

        let store = load_defaults_store();
        let unins = super::building_to_boundary_inputs(&building_unins, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs unins");
        let r5 = super::building_to_boundary_inputs(&building_r5, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs r5");

        // A programmatic slab carries no edge depth, so its perimeter
        // insulation enters the RC stack as a whole-slab layer.
        let unins_r: f64 = unins[0]
            .precomputed_rc
            .iter()
            .map(|layer| layer.resistance_m2_k_w)
            .sum();
        let r5_r: f64 = r5[0]
            .precomputed_rc
            .iter()
            .map(|layer| layer.resistance_m2_k_w)
            .sum();
        assert!(
            (r5_r - (unins_r + 0.88)).abs() < 1e-12,
            "R-5 perimeter insulation should add 0.88 m2K/W: unins={unins_r:.4}, R5={r5_r:.4}"
        );
        assert_eq!(r5[0].precomputed_rc[0].capacitance_kj_m2_k, 0.0);
        assert!(r5[0].reported_r_total_m2_k_w.is_none());
    }

    /// Non-slab boundaries are unaffected by the slab Kiva path.
    #[test]
    fn wall_boundary_unaffected_by_slab_iso13370() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "wall-1".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(3.0),
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                framing_factor: None,
                construction_type: None,
                finish_type: None,
                insulation_details: Some("Uninsulated".to_string()),
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };

        let store = load_defaults_store();
        let inputs = super::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");

        assert_eq!(inputs.len(), 1);
        // Wall should have a non-zero exterior film (outdoor convection)
        assert!(
            inputs[0].r_film_exterior_m2_k_w > 0.0,
            "wall boundary must have non-zero exterior film"
        );
    }

    /// A material-layer boundary is unchanged by the opaque-R precedence
    /// (the numeric-fixes ledger's opaque-R precedence entry): a wall with a declared
    /// `AssemblyEffectiveRValue` of 23.0 (IP) and two explicit material
    /// layers takes the material path with the conversion's output the
    /// parent commit's on bits - no precomputed layers, the stated layers
    /// verbatim, and the fallback the declared R's material part minus the
    /// boundary's own films.
    #[test]
    fn material_layer_boundary_unchanged_by_the_declared_r() {
        let plywood = hares_input::hpxml::MaterialLayer {
            thickness_m: 0.02,
            conductivity_w_m_k: 0.13,
            density_kg_m3: 545.0,
            specific_heat_j_kg_k: 1215.0,
        };
        let batt = hares_input::hpxml::MaterialLayer {
            thickness_m: 0.14,
            conductivity_w_m_k: 0.043,
            density_kg_m3: 12.0,
            specific_heat_j_kg_k: 840.0,
        };
        let declared = hares_physics::units::r_value_ip_to_si(23.0);
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "mat-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(declared),
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![plywood.clone(), batt.clone()],
                framing_factor: None,
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let inputs = super::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");
        assert_eq!(inputs.len(), 1);
        let input = &inputs[0];
        assert!(
            input.precomputed_rc.is_empty(),
            "a material-layer boundary takes no LUT layers"
        );
        for (stated, carried) in [&plywood, &batt].iter().zip(&input.material_layers) {
            assert_eq!(carried.thickness_m.to_bits(), stated.thickness_m.to_bits());
            assert_eq!(
                carried.conductivity_w_m_k.to_bits(),
                stated.conductivity_w_m_k.to_bits()
            );
            assert_eq!(
                carried.density_kg_m3.to_bits(),
                stated.density_kg_m3.to_bits()
            );
            assert_eq!(
                carried.specific_heat_j_kg_k.to_bits(),
                stated.specific_heat_j_kg_k.to_bits()
            );
        }
        let films = input.r_film_interior_m2_k_w + input.r_film_exterior_m2_k_w;
        assert_eq!(
            input.fallback_r_m2_k_w.to_bits(),
            (declared - films).to_bits(),
            "the fallback is the declared R's material part, the parent commit's on bits"
        );
        // The read-back's material-path derivation, unchanged by the
        // opaque-R precedence: the
        // layers' resolved resistances and capacitances, on the parent
        // commit's bits (no framing factor: the conductivity passes
        // through; the capacitance is density times specific heat times
        // thickness).
        let expected_r: [u64; 2] = [
            (0.02_f64 / hares_envelope::boundary_rc::parallel_path_conductivity(0.13, None))
                .to_bits(),
            (0.14_f64 / hares_envelope::boundary_rc::parallel_path_conductivity(0.043, None))
                .to_bits(),
        ];
        let expected_c: [u64; 2] = [
            (plywood.density_kg_m3 * plywood.specific_heat_j_kg_k * plywood.thickness_m).to_bits(),
            (batt.density_kg_m3 * batt.specific_heat_j_kg_k * batt.thickness_m).to_bits(),
        ];
        for (index, layer) in input.material_layers.iter().enumerate() {
            let resolved_r = layer.thickness_m
                / hares_envelope::boundary_rc::parallel_path_conductivity(
                    layer.conductivity_w_m_k,
                    input.framing_factor,
                );
            let resolved_c = layer.density_kg_m3 * layer.specific_heat_j_kg_k * layer.thickness_m;
            assert_eq!(resolved_r.to_bits(), expected_r[index]);
            assert_eq!(resolved_c.to_bits(), expected_c[index]);
        }
    }

    /// A declared assembly R at or below the standard film sum is rejected
    /// only where the LUT or FallbackR path owns the resistance. Explicit
    /// material layers, fenestration Step 1, Kiva-coupled slabs, and typed
    /// foundation walls keep their own paths untouched.
    #[test]
    fn declared_r_below_standard_films_leaves_other_paths_untouched() {
        use hares_input::hpxml::{FoundationWallLayer, FoundationWallThermalSpec};

        let declared = 0.01;
        let store = load_defaults_store();

        let plywood = hares_input::hpxml::MaterialLayer {
            thickness_m: 0.02,
            conductivity_w_m_k: 0.13,
            density_kg_m3: 545.0,
            specific_heat_j_kg_k: 1215.0,
        };
        let material_building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "material-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(declared),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![plywood.clone()],
                tilt_deg: Some(90.0),
                ..slab_boundary(None, None)
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let material_inputs =
            building_to_boundary_inputs(&material_building, 1, &store, 2.0, 10.0, 10.0)
                .expect("explicit material layers own the resistance and are not rejected");
        assert!(material_inputs[0].precomputed_rc.is_empty());
        assert_eq!(material_inputs[0].material_layers.len(), 1);
        assert_eq!(
            material_inputs[0].material_layers[0]
                .conductivity_w_m_k
                .to_bits(),
            plywood.conductivity_w_m_k.to_bits()
        );
        assert_eq!(
            material_inputs[0].fallback_r_m2_k_w, 1e-6,
            "the explicit-material path keeps its legacy positive fallback clamp"
        );

        let window_building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Win1".to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(declared),
                exterior: hares_types::ZoneRef::Outdoor,
                tilt_deg: Some(90.0),
                ..slab_boundary(None, None)
            }],
            windows: vec![Window {
                id: "Win1".to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(1.8),
                shgc: Some(0.4),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let window_inputs =
            building_to_boundary_inputs(&window_building, 1, &store, 2.0, 10.0, 10.0)
                .expect("fenestration Step 1 owns the resistance and is not rejected");
        let (expected_r_glass, expected_r_int, expected_r_ext_nfrc) =
            hares_physics::solar::window_u_factor_decomposition(1.8).expect("valid U-factor");
        assert_eq!(
            window_inputs[0].r_film_interior_m2_k_w.to_bits(),
            expected_r_int.to_bits()
        );
        assert_eq!(
            window_inputs[0].fallback_r_m2_k_w.to_bits(),
            expected_r_glass.to_bits()
        );
        let conversion = crate::dwelling::envelope_lut::convert_building_boundaries(
            &window_building,
            1,
            &store,
            2.0,
            10.0,
            10.0,
            hares_input::LutFilterPolicy::RelaxAndWarn,
        )
        .expect("fenestration converts with site conditions");
        let local_wind = 2.0 * conversion.exterior_conditions[0].local_wind_factor;
        let (_, expected_r_ext_conv) = hares_physics::film_coefficients::film_resistances(
            90.0,
            hares_physics::film_coefficients::ZoneLabel::Conditioned,
            hares_physics::film_coefficients::ZoneLabel::Outdoor,
            local_wind,
            10.0,
            10.0,
            hares_physics::film_coefficients::SurfaceRoughness::VerySmooth,
        );
        let h_rad = hares_physics::constants::linearised_h_rad(
            0.84,
            10.0 + hares_physics::constants::CELSIUS_TO_KELVIN,
        );
        let expected_r_ext_site = 1.0 / (1.0 / expected_r_ext_conv + h_rad);
        assert_eq!(
            window_inputs[0].r_film_exterior_m2_k_w.to_bits(),
            expected_r_ext_site.to_bits(),
            "outdoor window exterior film is the site DOE-2 plus glass-radiation film"
        );
        assert!(
            (window_inputs[0].r_film_exterior_m2_k_w - expected_r_ext_nfrc).abs() > 1e-4,
            "outdoor window exterior film must not stay frozen at the NFRC Step-1 value"
        );

        let mut slab = slab_boundary(None, None);
        slab.assembly_r_value_m2_k_w = Some(declared);
        let slab_building = hares_input::Building {
            boundaries: vec![slab],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let slab_inputs = building_to_boundary_inputs(&slab_building, 1, &store, 2.0, 10.0, 10.0)
            .expect("the Kiva slab owns the resistance and is not rejected");
        assert_eq!(slab_inputs[0].precomputed_rc.len(), 1);
        assert_eq!(slab_inputs[0].r_film_exterior_m2_k_w, 0.0);
        assert!(slab_inputs[0].reported_r_total_m2_k_w.is_none());

        let typed_spec = FoundationWallThermalSpec {
            connected_space: None,
            depth_below_grade_m: 0.0,
            height_m: 2.4384,
            layers: vec![FoundationWallLayer {
                resistance_m2_k_w: 1.5,
                capacitance_kj_m2_k: 100.0,
            }],
        };
        let typed_building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "typed-fw".to_string(),
                boundary_type: BoundaryType::FoundationWall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(declared),
                exterior: hares_types::ZoneRef::Outdoor,
                tilt_deg: Some(90.0),
                foundation_wall_spec: Some(typed_spec),
                ..slab_boundary(None, None)
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let typed_inputs = building_to_boundary_inputs(&typed_building, 1, &store, 2.0, 10.0, 10.0)
            .expect("the typed foundation wall owns the resistance and is not rejected");
        assert_eq!(typed_inputs[0].precomputed_rc.len(), 1);
        assert_eq!(typed_inputs[0].precomputed_rc[0].resistance_m2_k_w, 1.5);
    }

    /// SteelFrame without framing factor on the LUT-miss path must error.
    /// ASHRAE HoF 2021 Ch. 27 requires
    /// the zone method for metal framing. When no <StudSpacing>, <StudWidth>,
    /// <FramingFactor>, or LUT match is available, the boundary must fail
    /// loudly rather than silently applying the softwood parallel-path formula.
    #[test]
    fn steel_frame_lut_miss_without_framing_factor_errors() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "steel-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(3.0),
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                framing_factor: None,
                construction_type: Some("SteelFrame".to_string()),
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: Some("__test_no_match__".to_string()),
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let result = super::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0);

        let err =
            result.expect_err("SteelFrame without framing factor on LUT-miss path must return Err");
        let msg = err.to_string();
        assert!(
            msg.contains("<StudSpacing>"),
            "error message must cite <StudSpacing>: {msg}",
        );
        assert!(
            msg.contains("<StudWidth>"),
            "error message must cite <StudWidth>: {msg}",
        );
    }

    /// The site's HPXML terrain drives the wind on every leakage path, as in
    /// OS-HPXML (airflow.rb:200-221); OCHRE assumes rural terrain whatever
    /// the site (utils/envelope.py:648-649). A file without a site type is
    /// OS-HPXML's default suburban (defaults.rb:817-818); the parser rejects
    /// any other value (`hpxml::building` tests).
    #[test]
    fn the_site_type_sets_the_terrain() {
        use hares_input::hpxml::SiteType;
        use hares_physics::infiltration::TerrainClass;
        for (site, terrain) in [
            (Some(SiteType::Rural), TerrainClass::Rural),
            (Some(SiteType::Suburban), TerrainClass::Suburban),
            (Some(SiteType::Urban), TerrainClass::Urban),
            (None, TerrainClass::Suburban),
        ] {
            assert_eq!(super::site_type_to_terrain(site.as_ref()), terrain);
        }
    }

    /// Exterior film resistance varies with finish_type: fiber cement siding
    /// (Very Rough, the dataset's cement siding record) must produce lower
    /// R_ext than vinyl siding (Smooth, the hollow-backed siding) at the same
    /// wind speed. If the finish type were bypassed, both boundaries would
    /// get identical R_ext and this test would fail.
    #[test]
    fn finish_type_roughness_changes_exterior_film_resistance() {
        let building = hares_input::Building {
            boundaries: vec![
                Boundary {
                    exterior_override: None,
                    id: "wall-vinyl".to_string(),
                    boundary_type: BoundaryType::Wall,
                    area_m2: 20.0,
                    azimuth_deg: Some(180.0),
                    assembly_r_value_m2_k_w: Some(3.0),
                    r_value_layers_m2_k_w: Vec::new(),
                    interior: hares_types::ZoneRef::modelled("conditioned"),
                    exterior: hares_types::ZoneRef::Outdoor,
                    material_layers: Vec::new(),
                    framing_factor: None,
                    construction_type: None,
                    finish_type: Some("vinyl siding".to_string()),
                    insulation_details: None,
                    has_radiant_barrier: false,
                    solar_absorptance: None,
                    emittance: None,
                    tilt_deg: Some(90.0),
                    lut_boundary_name: None,
                    partition_finish: None,
                    conductive_door_link: None,
                    floor_or_ceiling: None,
                    perimeter_m: None,
                    perimeter_insulation_r_m2_k_w: None,
                    foundation_depth_m: None,
                    slab_spec: None,
                    foundation_wall_spec: None,
                    subsurface_area_m2: 0.0,
                },
                Boundary {
                    exterior_override: None,
                    id: "wall-fiber-cement".to_string(),
                    boundary_type: BoundaryType::Wall,
                    area_m2: 20.0,
                    azimuth_deg: Some(180.0),
                    assembly_r_value_m2_k_w: Some(3.0),
                    r_value_layers_m2_k_w: Vec::new(),
                    interior: hares_types::ZoneRef::modelled("conditioned"),
                    exterior: hares_types::ZoneRef::Outdoor,
                    material_layers: Vec::new(),
                    framing_factor: None,
                    construction_type: None,
                    finish_type: Some("fiber cement siding".to_string()),
                    insulation_details: None,
                    has_radiant_barrier: false,
                    solar_absorptance: None,
                    emittance: None,
                    tilt_deg: Some(90.0),
                    lut_boundary_name: None,
                    partition_finish: None,
                    conductive_door_link: None,
                    floor_or_ceiling: None,
                    perimeter_m: None,
                    perimeter_insulation_r_m2_k_w: None,
                    foundation_depth_m: None,
                    slab_spec: None,
                    foundation_wall_spec: None,
                    subsurface_area_m2: 0.0,
                },
            ],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let inputs = super::building_to_boundary_inputs(&building, 1, &store, 4.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");
        assert_eq!(inputs.len(), 2);
        let r_vinyl = inputs[0].r_film_exterior_m2_k_w;
        let r_cement = inputs[1].r_film_exterior_m2_k_w;
        assert!(
            r_cement < r_vinyl,
            "fiber cement (VeryRough, Rf=2.17) R_ext={r_cement:.5} must be < vinyl siding \
             (Smooth, Rf=1.11) R_ext={r_vinyl:.5}; one roughness for both would give identical values"
        );
    }

    /// Interior endpoints resolve by exact canonical key: two zones sharing
    /// one derived lookup type keep distinct solver indices.
    #[test]
    fn resolve_interior_zone_idx_keeps_distinct_keys_apart() {
        let zone_a = Zone {
            key: hares_types::ZoneKey::from("zone_a"),
            kind: hares_types::SpaceKind::Indoor,
            conditioning: hares_types::Conditioning::Conditioned,
            display_name: None,
            residual_partition_mass_area_m2: None,
            floor_area_m2: Some(50.0),
            volume_m3: Some(100.0),
            attached_wall_ids: Vec::new(),
            duct_systems: Vec::new(),
            vented: false,
            ventilation_ach: None,
            ventilation_sla: None,
            height_m: None,
            hpxml_location: None,
            infiltration_weight: None,
            ventilation_flow_m3_s: None,
            ventilation_schedule_column: None,
            heating_setpoint_c: None,
            cooling_setpoint_c: None,
        };
        let zone_b = Zone {
            key: hares_types::ZoneKey::from("zone_b"),
            ..zone_a.clone()
        };
        let building = minimal_building(vec![zone_a, zone_b], Vec::new());
        let boundary = Boundary {
            interior: hares_types::ZoneRef::modelled("zone_b"),
            exterior: hares_types::ZoneRef::Outdoor,
            ..furniture_boundary("wall_b", ZoneType::Conditioned)
        };
        assert_eq!(
            resolve_interior_zone_idx(&building, &boundary, 2).expect("zone_b resolves"),
            1
        );
        assert_eq!(
            boundary_endpoint_zone_types(&building, &boundary)
                .expect("endpoint types resolve")
                .0,
            ZoneType::Conditioned
        );
    }

    /// A missing modelled key fails closed naming the boundary and the key.
    #[test]
    fn resolve_interior_zone_idx_missing_key_errors_naming_boundary() {
        let building = minimal_building(
            vec![zone_for_legacy_type(&ZoneType::Conditioned)],
            Vec::new(),
        );
        let boundary = Boundary {
            interior: hares_types::ZoneRef::modelled("missing_zone"),
            exterior: hares_types::ZoneRef::Outdoor,
            ..furniture_boundary("wall_missing", ZoneType::Conditioned)
        };
        let err = resolve_interior_zone_idx(&building, &boundary, 1)
            .expect_err("a boundary naming no modelled zone must fail closed");
        let text = err.to_string();
        assert!(text.contains("wall_missing"), "{text}");
        assert!(text.contains("missing_zone"), "{text}");
    }

    /// `ZoneRef::Other` fails closed with boundary and raw text context at
    /// both endpoint-type resolution and interior index resolution.
    #[test]
    fn other_zone_ref_fails_closed_with_boundary_context() {
        let building = minimal_building(
            vec![zone_for_legacy_type(&ZoneType::Conditioned)],
            Vec::new(),
        );
        let boundary = Boundary {
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Other("Bogus Space".to_string()),
            ..furniture_boundary("wall_bogus", ZoneType::Conditioned)
        };
        let err = boundary_endpoint_zone_types(&building, &boundary)
            .expect_err("an unrecognised exterior endpoint must fail closed");
        let text = err.to_string();
        assert!(text.contains("wall_bogus"), "{text}");
        assert!(text.contains("Bogus Space"), "{text}");

        let bad_interior = Boundary {
            interior: hares_types::ZoneRef::Other("Mystery".to_string()),
            exterior: hares_types::ZoneRef::Outdoor,
            ..furniture_boundary("wall_mystery", ZoneType::Conditioned)
        };
        let err = resolve_interior_zone_idx(&building, &bad_interior, 1)
            .expect_err("an unrecognised interior endpoint must fail closed");
        let text = err.to_string();
        assert!(text.contains("wall_mystery"), "{text}");
        assert!(text.contains("Mystery"), "{text}");
    }

    /// An adiabatic exterior endpoint resolves to the interior zone, and the
    /// normalized endpoint types pair maps it to that zone's derived type.
    #[test]
    fn adiabatic_exterior_resolves_to_the_interior_zone() {
        let building = minimal_building(
            vec![zone_for_legacy_type(&ZoneType::Conditioned)],
            Vec::new(),
        );
        let boundary = Boundary {
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Adiabatic,
            ..furniture_boundary("party_wall", ZoneType::Conditioned)
        };
        assert_eq!(
            resolve_exterior(&building, &boundary, 1).expect("adiabatic resolves"),
            hares_envelope::ExteriorTarget::Zone(0)
        );
        let (interior, exterior) =
            boundary_endpoint_zone_types(&building, &boundary).expect("types resolve");
        assert_eq!(
            (interior, exterior),
            (ZoneType::Conditioned, ZoneType::Conditioned)
        );
    }

    /// Legacy adjacent-to-adjacent labels may normalize to the conditioned
    /// type only when exactly one conditioned indoor zone exists; a multi-zone
    /// building has no unambiguous zone for them and fails closed.
    #[test]
    fn adjacent_adjacent_endpoints_fail_closed_when_no_sole_conditioned_zone_exists() {
        let mut zone_a = zone_for_legacy_type(&ZoneType::Conditioned);
        zone_a.key = hares_types::ZoneKey::from("zone_a");
        let mut zone_b = zone_for_legacy_type(&ZoneType::Conditioned);
        zone_b.key = hares_types::ZoneKey::from("zone_b");
        let building = minimal_building(vec![zone_a, zone_b], Vec::new());
        let boundary = Boundary {
            interior: hares_types::ZoneRef::Adiabatic,
            exterior: hares_types::ZoneRef::Adiabatic,
            ..furniture_boundary("party_floor", ZoneType::Conditioned)
        };
        let err = boundary_endpoint_zone_types(&building, &boundary)
            .expect_err("two conditioned zones leave the adjacent labels ambiguous");
        let text = err.to_string();
        assert!(text.contains("party_floor"), "{text}");
        assert!(text.contains("adjacent"), "{text}");

        let single = minimal_building(
            vec![zone_for_legacy_type(&ZoneType::Conditioned)],
            Vec::new(),
        );
        assert_eq!(
            boundary_endpoint_zone_types(&single, &boundary).expect("sole conditioned zone"),
            (ZoneType::Conditioned, ZoneType::Conditioned)
        );
    }

    /// An indoor-to-indoor partition is recognised by resolved zone indices,
    /// not by legacy type equality: two zones share the derived Conditioned
    /// type but remain distinct.
    #[test]
    fn boundary_is_indoor_interzone_distinguishes_same_type_distinct_zones() {
        let mut zone_a = zone_for_legacy_type(&ZoneType::Conditioned);
        zone_a.key = hares_types::ZoneKey::from("zone_a");
        let mut zone_b = zone_for_legacy_type(&ZoneType::Conditioned);
        zone_b.key = hares_types::ZoneKey::from("zone_b");
        let building = minimal_building(vec![zone_a, zone_b], Vec::new());
        assert!(boundary_is_indoor_interzone(
            &building,
            0,
            hares_envelope::ExteriorTarget::Zone(1)
        ));
        assert!(!boundary_is_indoor_interzone(
            &building,
            0,
            hares_envelope::ExteriorTarget::Zone(0)
        ));
        assert!(!boundary_is_indoor_interzone(
            &building,
            0,
            hares_envelope::ExteriorTarget::Outdoor
        ));
    }

    /// Even a zero-zone caller cannot bypass endpoint validation and receive
    /// a fabricated zone index.
    #[test]
    fn resolve_interior_zone_idx_zero_zones_still_fails_closed() {
        let building = minimal_building(Vec::new(), Vec::new());
        let boundary = furniture_boundary("w1", ZoneType::Conditioned);
        let err = resolve_interior_zone_idx(&building, &boundary, 0)
            .expect_err("no modelled zone exists to own the boundary");
        assert!(err.to_string().contains("w1"), "{err}");
        assert!(err.to_string().contains("conditioned"), "{err}");
    }

    /// Build a minimal DefaultsStore for tests that need one.
    pub(crate) fn load_defaults_store() -> hares_input::DefaultsStore {
        let defaults_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python/hares/defaults");
        hares_input::DefaultsStore::load(&defaults_path)
            .expect("DefaultsStore must be loadable from project defaults/ directory")
    }

    /// Window U-factor >= ~10 produces negative r_glass in
    /// `window_u_factor_decomposition` because the EnergyPlus film-resistance
    /// correlations yield r_int + r_ext > 1/U. The error must propagate through
    /// `building_to_boundary_inputs` as `HaresError::Physics`, not silently
    /// clamp to zero.
    ///
    /// Regression: T-0145 — negative r_glass was previously clamped with
    /// `.max(0.0)` before the `< 0.0` check, making the error path dead.
    #[test]
    fn window_u_factor_too_high_propagates_physics_error() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Win1".to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                tilt_deg: Some(90.0),
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            windows: vec![Window {
                id: "Win1".to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(10.0),
                shgc: Some(0.6),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let result = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0);
        let err = result.expect_err("U=10 window must produce physics error");
        assert!(
            matches!(err, HaresError::Physics(_)),
            "error must be HaresError::Physics, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("r_glass"),
            "error message must mention r_glass, got: {msg}"
        );
        assert!(
            msg.contains("EnergyPlus"),
            "error message must mention EnergyPlus correlation range, got: {msg}"
        );
    }

    /// Fenestration boundary with U-factor = 0.0 is rejected by the
    /// boundary-construction validation in `building_to_boundary_inputs`
    /// before any physics computation occurs.
    ///
    /// Regression: T-0571 round 2 — `u_factor_w_m2_k: Some(0.0)` reached the
    /// invariant comparison in solver_builder with a TARP-derived fallback,
    /// producing a false "r_glass divergence" panic. The fix (round 3) rejects
    /// non-positive U-factors here with a named `HaresError::Dwelling`.
    #[test]
    fn window_zero_u_factor_rejected_in_boundary_construction() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Win1".to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                tilt_deg: Some(90.0),
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            windows: vec![Window {
                id: "Win1".to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(0.0),
                shgc: Some(0.6),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let result = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0);
        let err = result.expect_err("U=0 window must produce Dwelling error");
        assert!(
            matches!(err, HaresError::Dwelling(_)),
            "error must be HaresError::Dwelling, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("missing or non-positive"),
            "error message must mention 'missing or non-positive', got: {msg}"
        );
        assert!(
            msg.contains("HPXML"),
            "error message must mention HPXML, got: {msg}"
        );
    }

    /// Negative U-factor follows the same validation path as
    /// `Some(0.0)`. The `filter(|&u| u > 0.0)` guard at
    /// conversions.rs:308 excludes both zero and negative values,
    /// routing them to the `HaresError::Dwelling` return.
    #[test]
    fn window_negative_u_factor_rejected_in_boundary_construction() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "Win1".to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                tilt_deg: Some(90.0),
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            windows: vec![Window {
                id: "Win1".to_string(),
                area_m2: 4.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(-0.5),
                shgc: Some(0.6),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let result = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0);
        let err = result.expect_err("U=-0.5 window must produce Dwelling error");
        assert!(
            matches!(err, HaresError::Dwelling(_)),
            "error must be HaresError::Dwelling, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("missing or non-positive"),
            "error message must mention 'missing or non-positive', got: {msg}"
        );
    }

    /// Skylight U-factor decomposition follows the same EnergyPlus Simple
    /// Window Model Step 1 path as a Window, verifying that the fenestration
    /// code path is wired for the new `BoundaryType::Skylight` variant.
    #[test]
    fn skylight_u_factor_decomposition_uses_fenestration_path() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "SK1".to_string(),
                boundary_type: BoundaryType::Skylight,
                area_m2: 2.0,
                azimuth_deg: Some(0.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                tilt_deg: Some(0.0),
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            skylights: vec![Window {
                id: "SK1".to_string(),
                area_m2: 2.0,
                azimuth_deg: Some(0.0),
                u_factor_w_m2_k: Some(0.55),
                shgc: Some(0.30),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let result = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0);
        let inputs = result.expect("skylight with U=0.55 should produce valid boundary inputs");
        assert_eq!(inputs.len(), 1, "building has one boundary (the skylight)");
        let sk_input = &inputs[0];
        // Verify the skylight uses the fenestration U-factor path (r_glass > 0)
        // rather than the opaque fallback-R path.
        assert!(
            sk_input.fallback_r_m2_k_w > 0.0,
            "skylight fallback_r should be derived from U-factor, got {}",
            sk_input.fallback_r_m2_k_w
        );
        // Interior emissivity should be 0.84 (EMISSIVITY_WINDOW = NFRC glass)
        assert!(
            (sk_input.interior_emissivity - 0.84).abs() < 1e-9,
            "skylight interior emissivity should be 0.84 (NFRC), got {}",
            sk_input.interior_emissivity
        );
    }

    /// Integration test: full window boundary construction pipeline.
    ///
    /// Verifies that for fenestration boundaries with valid U-factor, the E+
    /// Step 1 polynomial `r_glass` flows through to `fallback_r_m2_k_w` and
    /// the film resistances match the E+ polynomial (not TARP), even at
    /// non-NFRC conditions (high wind speed).
    #[test]
    fn window_boundary_input_carries_eplus_r_glass_and_film_resistances() {
        // NFRC-typical U=1.8 double-pane low-e.
        let u_factor = 1.8;
        let window_id = "Wint";

        let n_film_resistances = [
            // NFRC conditions: moderate wind (2 m/s), moderate ΔT.
            (2.0, 10.0, "NFRC"),
            // Non-NFRC: high wind (15 m/s — storm conditions), extreme ΔT.
            (15.0, 35.0, "high-wind"),
        ];

        for &(wind_m_s, _delta_t_k, label) in &n_film_resistances {
            let building = hares_input::Building {
                boundaries: vec![Boundary {
                    exterior_override: None,
                    id: window_id.to_string(),
                    boundary_type: BoundaryType::Window,
                    area_m2: 4.0,
                    azimuth_deg: Some(180.0),
                    assembly_r_value_m2_k_w: None,
                    r_value_layers_m2_k_w: vec![],
                    interior: hares_types::ZoneRef::modelled("conditioned"),
                    exterior: hares_types::ZoneRef::Outdoor,
                    material_layers: vec![],
                    construction_type: None,
                    finish_type: None,
                    insulation_details: None,
                    has_radiant_barrier: false,
                    solar_absorptance: None,
                    emittance: None,
                    lut_boundary_name: None,
                    partition_finish: None,
                    conductive_door_link: None,
                    floor_or_ceiling: None,
                    tilt_deg: Some(90.0),
                    framing_factor: None,
                    perimeter_m: None,
                    perimeter_insulation_r_m2_k_w: None,
                    foundation_depth_m: None,
                    slab_spec: None,
                    foundation_wall_spec: None,
                    subsurface_area_m2: 0.0,
                }],
                windows: vec![Window {
                    id: window_id.to_string(),
                    area_m2: 4.0,
                    azimuth_deg: Some(180.0),
                    u_factor_w_m2_k: Some(u_factor),
                    shgc: Some(0.40),
                    interior_shading_fraction: 1.0,
                    winter_shading_fraction: 1.0,
                    fraction_operable: 0.0,
                    exterior_shading_summer: 1.0,
                    exterior_shading_winter: 1.0,
                    attached_to_wall_id: None,
                    height: None,
                    overhang: None,
                }],
                ..minimal_building(
                    vec![Zone {
                        key: hares_types::ZoneKey::from("conditioned"),
                        kind: hares_types::SpaceKind::Indoor,
                        conditioning: hares_types::Conditioning::Conditioned,
                        display_name: None,
                        residual_partition_mass_area_m2: None,
                        floor_area_m2: Some(100.0),
                        volume_m3: Some(250.0),
                        attached_wall_ids: vec![],
                        duct_systems: vec![],
                        vented: false,
                        ventilation_ach: None,
                        ventilation_sla: None,
                        height_m: None,
                        hpxml_location: None,
                        infiltration_weight: None,
                        ventilation_flow_m3_s: None,
                        ventilation_schedule_column: None,
                        heating_setpoint_c: None,
                        cooling_setpoint_c: None,
                    }],
                    vec![],
                )
            };
            let store = load_defaults_store();
            let inputs = building_to_boundary_inputs(&building, 1, &store, wind_m_s, 10.0, 10.0)
                .unwrap_or_else(|e| panic!("building_to_boundary_inputs failed at {label}: {e}"));
            assert_eq!(inputs.len(), 1, "{label}: expected 1 boundary input");
            let bi = &inputs[0];

            // The E+ Step 1 polynomial values for U=1.8:
            // r_int = 1/(0.359073·ln(1.8) + 6.949915) ≈ 0.139646
            // r_ext = 1/(0.025342·1.8 + 29.163853)    ≈ 0.034236
            // r_glass = 1/1.8 − r_int − r_ext          ≈ 0.381674
            let (expected_r_glass, expected_r_int, _expected_r_ext_nfrc) =
                hares_physics::solar::window_u_factor_decomposition(u_factor)
                    .expect("valid U-factor");

            assert!(
                (bi.r_film_interior_m2_k_w - expected_r_int).abs() < 1e-5,
                "{label}: r_film_int must be E+ polynomial value {expected_r_int:.6}, \
                 got {:.6}",
                bi.r_film_interior_m2_k_w
            );
            assert!(
                (bi.fallback_r_m2_k_w - expected_r_glass).abs() < 1e-5,
                "{label}: fallback_r_m2_k_w must be E+ polynomial r_glass \
                 {expected_r_glass:.6}, got {:.6}",
                bi.fallback_r_m2_k_w
            );

            // Outdoor fenestration's exterior film follows the site DOE-2
            // convection and glass radiation, so wind changes it.
            if label == "high-wind" {
                let low_wind = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
                    .expect("low-wind conversion succeeds");
                assert!(
                    bi.r_film_exterior_m2_k_w < low_wind[0].r_film_exterior_m2_k_w,
                    "{label}: high wind must lower the window combined exterior film: \
                     high={:.6}, low={:.6}",
                    bi.r_film_exterior_m2_k_w,
                    low_wind[0].r_film_exterior_m2_k_w
                );
            }
        }
    }

    /// Boundary with no R-value sources (no AssemblyEffectiveRValue, no
    /// NominalRValue layers) falls back to DEFAULT_R_M2_K_W in the output
    /// `fallback_r_m2_k_w` field.
    #[test]
    fn no_r_value_sources_falls_back_to_default_r() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "no-r-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: Some("__test_no_match__".to_string()),
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let inputs = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");
        assert_eq!(inputs.len(), 1);
        // The default R-value fallback is 2.5 m²·K/W.
        const EXPECTED: f64 = 2.5;
        assert!(
            (inputs[0].fallback_r_m2_k_w - EXPECTED).abs() < 1e-9,
            "boundary with no R-value sources should get default fallback_r_m2_k_w={EXPECTED}, got {}",
            inputs[0].fallback_r_m2_k_w
        );
    }

    /// A boundary whose only material layer is unusable (zero conductivity)
    /// is dropped by `plan_material_layers`'s usable-layer filter, so the
    /// default 2.5 m²·K/W resistance is actually applied. It must be reported
    /// as a default-R fallback, not mistaken for a layer-backed boundary.
    #[cfg(feature = "observe")]
    #[test]
    fn boundary_with_only_invalid_material_layers_reports_the_default_r_fallback() {
        let unusable = hares_input::hpxml::MaterialLayer {
            thickness_m: 0.02,
            conductivity_w_m_k: 0.0,
            density_kg_m3: 545.0,
            specific_heat_j_kg_k: 1215.0,
        };
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "invalid-layer-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: vec![unusable],
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: Some("__test_no_match__".to_string()),
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let inputs = super::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");
        assert_eq!(inputs.len(), 1);
        assert!(
            inputs[0].used_default_r,
            "a boundary whose only material layer is unusable takes the default R fallback"
        );
    }

    /// Boundaries that resolve thermal resistance via the envelope LUT, the
    /// Kiva-coupled slab ground model, or window U-factor decomposition never
    /// apply the 2.5 m2*K/W default and must report `used_default_r ==
    /// false`, whereas a boundary that misses the LUT with no declared R
    /// still reports `true`.
    #[cfg(feature = "observe")]
    #[test]
    fn lut_slab_and_window_boundaries_do_not_report_default_r_fallback() {
        let base_boundary =
            |id: &str,
             boundary_type: BoundaryType,
             exterior_zone: Option<ZoneType>,
             lut_boundary_name: Option<String>| Boundary {
                exterior_override: None,
                id: id.to_string(),
                boundary_type,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: legacy_zone_ref(
                    &exterior_zone.expect("test boundary names an exterior zone"),
                ),
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                framing_factor: None,
                perimeter_m: Some(18.0),
                perimeter_insulation_r_m2_k_w: Some(0.0),
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            };
        let building = hares_input::Building {
            boundaries: vec![
                base_boundary(
                    "lut-interior-wall",
                    BoundaryType::Wall,
                    Some(ZoneType::Conditioned),
                    Some("Interior Wall".to_string()),
                ),
                base_boundary(
                    "slab-iso13370",
                    BoundaryType::Slab,
                    Some(ZoneType::Ground),
                    None,
                ),
                base_boundary(
                    "window-ufactor",
                    BoundaryType::Window,
                    Some(ZoneType::Outdoor),
                    None,
                ),
                base_boundary(
                    "genuine-missing-r",
                    BoundaryType::Wall,
                    Some(ZoneType::Outdoor),
                    Some("__test_no_match__".to_string()),
                ),
            ],
            windows: vec![Window {
                id: "window-ufactor".to_string(),
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                u_factor_w_m2_k: Some(2.0),
                shgc: Some(0.4),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let inputs = super::building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");
        assert_eq!(inputs.len(), 4);
        assert!(
            !inputs[0].precomputed_rc.is_empty(),
            "LUT wall must resolve precomputed layers"
        );
        assert!(
            !inputs[0].used_default_r,
            "LUT-backed boundary must not report default-R fallback"
        );
        assert!(
            !inputs[1].used_default_r,
            "Kiva slab boundary must not report default-R fallback"
        );
        assert!(
            !inputs[2].used_default_r,
            "U-factor window boundary must not report default-R fallback"
        );
        assert!(
            inputs[3].used_default_r,
            "genuine missing-R LUT-miss boundary must still report default-R fallback"
        );
    }

    /// Boundary with a valid AssemblyEffectiveRValue computes the exact
    /// material-only fallback R-value (assembly R minus the standard films)
    /// without falling back to the default.
    #[test]
    fn valid_assembly_r_value_produces_correct_fallback_r() {
        let assembly_r = 3.5; // m²·K/W
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "r35-wall".to_string(),
                boundary_type: BoundaryType::Wall,
                area_m2: 20.0,
                azimuth_deg: Some(180.0),
                assembly_r_value_m2_k_w: Some(assembly_r),
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::Outdoor,
                material_layers: Vec::new(),
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: Some("__test_no_match__".to_string()),
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                framing_factor: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            ..minimal_building(
                vec![Zone {
                    key: hares_types::ZoneKey::from("conditioned"),
                    kind: hares_types::SpaceKind::Indoor,
                    conditioning: hares_types::Conditioning::Conditioned,
                    display_name: None,
                    residual_partition_mass_area_m2: None,
                    floor_area_m2: Some(100.0),
                    volume_m3: Some(250.0),
                    attached_wall_ids: Vec::new(),
                    duct_systems: Vec::new(),
                    vented: false,
                    ventilation_ach: None,
                    ventilation_sla: None,
                    height_m: None,
                    hpxml_location: None,
                    infiltration_weight: None,
                    ventilation_flow_m3_s: None,
                    ventilation_schedule_column: None,
                    heating_setpoint_c: None,
                    cooling_setpoint_c: None,
                }],
                Vec::new(),
            )
        };
        let store = load_defaults_store();
        let inputs = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("building_to_boundary_inputs");
        assert_eq!(inputs.len(), 1);
        // Assembly R-value 3.5 m²·K/W includes the standard films; the
        // FallbackR material resistance is the declared value minus the
        // OpenStudio-HPXML exterior-wall standard film sum.
        let standard_films = hares_physics::film_coefficients::standard_combined_air_film_r(
            hares_physics::film_coefficients::StandardAirFilmBoundary {
                boundary_type: hares_physics::film_coefficients::AirFilmBoundaryType::Wall,
                tilt_deg: 90.0,
                floor_or_ceiling: None,
                exterior_adjacent: true,
            },
        );
        assert_eq!(
            inputs[0].fallback_r_m2_k_w.to_bits(),
            (assembly_r - standard_films).to_bits(),
            "the FallbackR material resistance is declared minus the standard films on bits"
        );
    }

    // ── chrono_to_std_duration tests ──────────────────────────────────

    #[test]
    fn chrono_to_std_duration_positive_round_trips() {
        let d = chrono::Duration::seconds(60);
        let result = chrono_to_std_duration(d).expect("positive duration should convert");
        assert_eq!(result, std::time::Duration::from_millis(60_000));
    }

    #[test]
    fn chrono_to_std_duration_zero_returns_io_error() {
        let d = chrono::Duration::zero();
        let err = chrono_to_std_duration(d).expect_err("zero duration must error");
        assert!(
            matches!(err, HaresError::Io(_)),
            "error must be HaresError::Io, got {:?}",
            err
        );
    }

    #[test]
    fn chrono_to_std_duration_negative_returns_io_error() {
        let d = chrono::Duration::seconds(-1);
        let err = chrono_to_std_duration(d).expect_err("negative duration must error");
        assert!(
            matches!(err, HaresError::Io(_)),
            "error must be HaresError::Io, got {:?}",
            err
        );
    }

    // ── duration_to_u32_secs tests ────────────────────────────────────

    #[test]
    fn duration_to_u32_secs_positive_round_trips() {
        let d = chrono::Duration::seconds(3600);
        let result = duration_to_u32_secs(d).expect("positive duration should convert");
        assert_eq!(result, 3600);
    }

    #[test]
    fn duration_to_u32_secs_zero_returns_io_error() {
        let d = chrono::Duration::zero();
        let err = duration_to_u32_secs(d).expect_err("zero duration must error");
        assert!(
            matches!(err, HaresError::Io(_)),
            "error must be HaresError::Io, got {:?}",
            err
        );
    }

    #[test]
    fn duration_to_u32_secs_negative_returns_io_error() {
        let d = chrono::Duration::seconds(-1);
        let err = duration_to_u32_secs(d).expect_err("negative duration must error");
        assert!(
            matches!(err, HaresError::Io(_)),
            "error must be HaresError::Io, got {:?}",
            err
        );
    }

    #[test]
    fn duration_to_u32_secs_exceeds_u32_range_returns_io_error() {
        let d = chrono::Duration::seconds(u32::MAX as i64 + 1);
        let err = duration_to_u32_secs(d).expect_err("duration exceeding u32 range must error");
        assert!(
            matches!(err, HaresError::Io(_)),
            "error must be HaresError::Io, got {:?}",
            err
        );
    }

    // ── zone_type_to_label tests ──────────────────────────────────────

    #[test]
    fn zone_type_to_label_other_is_an_error() {
        let err = zone_type_to_label("wall_1", &ZoneType::Other("Bogus".to_string()))
            .expect_err("an unrecognised zone type must be an error, not a substituted label");
        let message = err.to_string();
        assert!(
            message.contains("Bogus"),
            "the error must name the unrecognised text, got: {message}"
        );
        assert!(
            message.contains("wall_1"),
            "the error must name the boundary, got: {message}"
        );
    }

    // ── resolve_exterior tests ────────────────────────────────────────

    #[test]
    fn resolve_exterior_unknown_modelled_key_errors_naming_boundary() {
        let building = minimal_building(
            vec![zone_for_legacy_type(&ZoneType::Conditioned)],
            Vec::new(),
        );
        let boundary = Boundary {
            exterior_override: None,
            id: "none_ext".to_string(),
            exterior: hares_types::ZoneRef::modelled("missing_zone"),
            ..furniture_boundary("unused", ZoneType::Conditioned)
        };
        let err = resolve_exterior(&building, &boundary, 1)
            .expect_err("an exterior endpoint naming no modelled zone is an error");
        let text = err.to_string();
        assert!(text.contains("none_ext"), "{text}");
        assert!(text.contains("missing_zone"), "{text}");
    }

    #[test]
    fn resolve_exterior_other_maps_to_outdoor() {
        let building = minimal_building(
            vec![Zone {
                key: hares_types::ZoneKey::from("conditioned"),
                kind: hares_types::SpaceKind::Indoor,
                conditioning: hares_types::Conditioning::Conditioned,
                display_name: None,
                residual_partition_mass_area_m2: None,
                floor_area_m2: Some(100.0),
                volume_m3: Some(250.0),
                attached_wall_ids: Vec::new(),
                duct_systems: Vec::new(),
                vented: false,
                ventilation_ach: None,
                ventilation_sla: None,
                height_m: None,
                hpxml_location: None,
                infiltration_weight: None,
                ventilation_flow_m3_s: None,
                ventilation_schedule_column: None,
                heating_setpoint_c: None,
                cooling_setpoint_c: None,
            }],
            Vec::new(),
        );
        let boundary = Boundary {
            exterior_override: None,
            id: "other_ext".to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 10.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: hares_types::ZoneRef::modelled("conditioned"),
            exterior: hares_types::ZoneRef::Other("Foobar".to_string()),
            material_layers: Vec::new(),
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            lut_boundary_name: None,
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        };
        let result = resolve_exterior(&building, &boundary, 1);
        // Unrecognised exterior zone text is an error naming it:
        // the pre-fix code defaulted to Outdoor and the input's text was
        // silently discarded.
        let err = result.expect_err("unrecognised exterior zone text is an error");
        let message = err.to_string();
        assert!(
            message.contains("Foobar"),
            "the error must name the unrecognised text, got: {message}"
        );
        assert!(
            message.contains("other_ext"),
            "the error must name the boundary, got: {message}"
        );
    }

    // ── overrides of raw-parameter loads ────────────────────────────────

    /// A load of each kind, by a class registered as that kind, resolved
    /// with a four-phase cycle so the wet appliance's phase keys exist.
    const LOAD_OF_EACH_KIND: [&str; 3] = ["Plug Loads", "Cooking Range", "Dishwasher"];

    fn raw_load_spec(class: &str) -> hares_input::EquipmentSpec {
        let Value::Object(parameters) = json!({ "sensible_gain_fraction": 0.5, "phase_len": 4 })
        else {
            unreachable!()
        };
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: class.to_string(),
            fuel_type: FuelType::Electric,
            parameters,
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    /// A key of each form on `params`'s list, a numbered one by its first
    /// member, with the kind the load reads it as.
    fn listed_keys(
        params: &hares_equipment::RawParams,
    ) -> Vec<(String, hares_equipment::ParamKind)> {
        params
            .params()
            .map(|param| {
                let key = match param.form {
                    hares_equipment::ParamForm::Key(name) => name.to_string(),
                    hares_equipment::ParamForm::Indexed { prefix, suffix, .. } => {
                        format!("{prefix}0{suffix}")
                    }
                };
                (key, param.kind)
            })
            .collect()
    }

    /// A value of `kind`, and one of another kind.
    fn values_of(kind: hares_equipment::ParamKind) -> (Value, Value) {
        use hares_equipment::ParamKind;
        match kind {
            ParamKind::Number => (json!(1.0), json!("1")),
            ParamKind::Text => (json!("constant"), json!(1.0)),
            ParamKind::Bool => (json!(true), json!(1.0)),
            ParamKind::NumberList => (json!([1.0]), json!(1.0)),
        }
    }

    /// The keys of a raw config's parameters.
    fn raw_keys(cfg: &hares_equipment::EquipmentConfig) -> Vec<&String> {
        match &cfg.payload {
            hares_equipment::ConfigPayload::Raw { data } => data.keys().collect(),
            hares_equipment::ConfigPayload::Typed { .. } => panic!("a raw payload"),
        }
    }

    fn rejected_key(spec: &hares_input::EquipmentSpec, overrides: &Value) -> Option<String> {
        match merged_equipment_config(spec, overrides) {
            Ok(_) => None,
            Err(HaresError::InvalidEquipmentParameter { key, .. }) => Some(key),
            Err(other) => panic!("{}: not a parameter error: {other}", spec.name),
        }
    }

    /// Derived from the lists, so a key added to a load's list is covered:
    /// every key a load kind reads takes an override of the kind it reads
    /// (`equipment_id` aside, which ids reserve) and rejects one of another
    /// kind, and every other key is rejected by name: the other kinds' keys
    /// this kind does not read, a misspelling of each of its own, and a
    /// numbered key past its family's count.
    #[test]
    fn a_load_takes_an_override_of_exactly_the_parameters_it_reads() {
        for class in LOAD_OF_EACH_KIND {
            let spec = raw_load_spec(class);
            let params = hares_equipment::raw_params_for_class(class).expect("a load class");
            let own = listed_keys(params);
            for (key, kind) in &own {
                let (value, wrong) = values_of(*kind);
                let rejected = rejected_key(&spec, &json!({ class: { key.as_str(): value } }));
                if key == hares_equipment::config::KEY_EQUIPMENT_ID {
                    assert_eq!(rejected.as_deref(), Some(key.as_str()), "{class}");
                    continue;
                }
                assert_eq!(rejected, None, "{class} must take an override of {key}");
                assert_eq!(
                    rejected_key(&spec, &json!({ class: { key.as_str(): wrong } })).as_deref(),
                    Some(key.as_str()),
                    "{class} must reject {key} given {wrong}"
                );
            }
            let mut others: Vec<String> = hares_equipment::raw_params::ALL
                .iter()
                .flat_map(|other| listed_keys(other))
                .map(|(key, _)| key)
                .filter(|key| !params.names(key))
                .collect();
            others.extend(own.iter().map(|(key, _)| format!("{key}x")));
            others.extend([
                "month_multiplier_12".to_string(),
                "phase_4_power_w".to_string(),
            ]);
            others.push("fuel_type".to_string());
            for key in others
                .iter()
                .filter(|key| !params.reads(key, &|name| spec.parameters.get(name)))
            {
                let overrides = json!({ class: { key.as_str(): 1.0 } });
                assert_eq!(
                    rejected_key(&spec, &overrides).as_deref(),
                    Some(key.as_str()),
                    "{class} must reject an override of {key}"
                );
            }
        }
    }

    /// The rejection names the parameters the load does read.
    #[test]
    fn a_rejected_override_lists_what_the_load_reads() {
        let err = merged_equipment_config(
            &raw_load_spec("Plug Loads"),
            &json!({ "Plug Loads": { "usage_multiplir": 2.0 } }),
        )
        .expect_err("a misspelt parameter");
        let message = err.to_string();
        for key in [
            "usage_multiplier",
            "power_constant_w",
            "month_multiplier_<n>",
        ] {
            assert!(message.contains(key), "{key} missing from: {message}");
        }
    }

    /// A wildcard parameter a load does not read is skipped for that load;
    /// one it reads reaches it, under either wildcard spelling.
    #[test]
    fn a_wildcard_reaches_the_loads_that_read_its_parameters() {
        for wildcard in ["all", "*"] {
            let overrides = json!({ wildcard: { "usage_multiplier": 2.0, "n_units": 3.0 } });
            let plug = merged_equipment_config(&raw_load_spec("Plug Loads"), &overrides)
                .expect("the scheduled load takes the usage multiplier");
            assert_eq!(plug.get_f64("usage_multiplier"), Some(2.0), "{wildcard}");
            assert!(!raw_keys(&plug).iter().any(|key| *key == "n_units"));
            let washer = merged_equipment_config(&raw_load_spec("Dishwasher"), &overrides)
                .expect("the wet appliance takes the unit count");
            assert_eq!(washer.get_f64("n_units"), Some(3.0), "{wildcard}");
            assert!(
                !raw_keys(&washer)
                    .iter()
                    .any(|key| *key == "usage_multiplier")
            );
        }
    }

    /// A numbered wildcard key reaches a load only within its family's
    /// count as every layer leaves it: a four-phase dishwasher skips a
    /// fifth phase unless the wildcard also lengthens its cycle.
    #[test]
    fn a_wildcard_numbered_key_reaches_a_load_within_its_count() {
        let washer = raw_load_spec("Dishwasher");
        let short =
            merged_equipment_config(&washer, &json!({ "all": { "phase_4_power_w": 1000.0 } }))
                .expect("skipped for a four-phase cycle");
        assert!(!raw_keys(&short).iter().any(|key| *key == "phase_4_power_w"));
        let long = merged_equipment_config(
            &washer,
            &json!({ "all": { "phase_len": 5, "phase_4_power_w": 1000.0 } }),
        )
        .expect("the fifth phase exists");
        assert_eq!(long.get_f64("phase_4_power_w"), Some(1000.0));
    }

    /// Both wildcard spellings are an error, never one shadowing the other.
    #[test]
    fn both_wildcard_spellings_are_an_error() {
        let overrides = json!({ "all": { "usage_multiplier": 2.0 }, "*": { "zone_id": 1 } });
        let err = merged_equipment_config(&raw_load_spec("Plug Loads"), &overrides)
            .expect_err("two wildcards");
        assert!(err.to_string().contains("both 'all' and '*'"), "{err}");
        let err = validate_wildcard_override(&overrides, &[&raw_load_spec("Plug Loads")])
            .expect_err("two wildcards");
        assert!(err.to_string().contains("both 'all' and '*'"), "{err}");
    }

    /// A wildcard parameter no equipment of the dwelling reads is a
    /// misspelling, rejected by name; one some equipment reads is not.
    #[test]
    fn a_wildcard_parameter_must_be_read_by_some_equipment() {
        let plug = raw_load_spec("Plug Loads");
        let washer = raw_load_spec("Dishwasher");
        let furnace = gas_furnace_spec();
        let population = [&plug, &washer, &furnace];
        for overrides in [
            json!({ "all": { "usage_multiplier": 2.0 } }),
            json!({ "*": { "n_units": 2.0 } }),
            json!({ "all": { "afue": 0.9 } }),
            json!({ "all": { "frac_sensible": 0.4 } }),
            json!({ "all": { "zip": { "pf": 0.9 } } }),
        ] {
            validate_wildcard_override(&overrides, &population)
                .unwrap_or_else(|err| panic!("{overrides}: {err}"));
        }
        for (wildcard, key) in [
            ("all", "usage_multiplir"),
            ("*", "afuee"),
            ("all", "month_multiplier_12"),
            ("*", "phase_4_power_w"),
        ] {
            let err = validate_wildcard_override(&json!({ wildcard: { key: 2.0 } }), &population)
                .expect_err("read by no equipment");
            assert!(
                matches!(&err, HaresError::InvalidEquipmentParameter { key: k, .. } if k == key),
                "{err}"
            );
            assert!(err.to_string().contains(wildcard), "{err}");
        }
        let err = validate_wildcard_override(&json!({ "all": { "n_units": 2.0 } }), &[&plug])
            .expect_err("no wet appliance reads it here");
        assert!(err.to_string().contains("n_units"), "{err}");
        validate_wildcard_override(
            &json!({ "all": { "phase_4_power_w": 1000.0 }, "Dishwasher": { "phase_len": 5 } }),
            &population,
        )
        .expect("the dishwasher's own entry gives it a fifth phase");
        let raw_ev = raw_load_spec("EV");
        let err =
            validate_wildcard_override(&json!({ "all": { "soc_max": 0.9 } }), &[&plug, &raw_ev])
                .expect_err("a raw spec no list declares vouches for no parameter");
        assert!(err.to_string().contains("soc_max"), "{err}");
    }

    /// The typed furnace takes the wildcard parameters its schema has and
    /// skips the loads' ones.
    #[test]
    fn a_typed_config_takes_the_wildcard_parameters_its_schema_has() {
        let overrides = json!({ "all": { "afue": 0.9, "usage_multiplier": 2.0 } });
        let merged = merged_equipment_config(&gas_furnace_spec(), &overrides)
            .expect("the furnace skips the load parameter");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("typed");
        assert!((cfg.afue - 0.9).abs() < 1e-12);
    }

    /// Reserved wildcard sidecars are not typed-payload fields and must not
    /// make a later class-specific wildcard key look readable to every typed
    /// config. A furnace skips PV's tilt while still taking the bus sidecar.
    #[test]
    fn wildcard_sidecars_do_not_widen_typed_parameter_reads() {
        let merged = merged_equipment_config(
            &gas_furnace_spec(),
            &json!({"all": {"electrical_bus_id": 2, "tilt_deg": 45.0}}),
        )
        .expect("the furnace takes the bus and skips the PV-only field");
        assert_eq!(merged.electrical_bus_id, hares_types::BusId(2));
        assert!(
            typed_payload(&merged).get("tilt_deg").is_none(),
            "PV's tilt must not leak into the furnace payload"
        );
    }

    /// The reserved `zip` object reaches a load from its own entry and from
    /// a wildcard; `equipment_id` is rejected from either.
    #[test]
    fn reserved_override_keys() {
        for overrides in [
            json!({ "Plug Loads": { "zip": { "pf": 0.9 } } }),
            json!({ "all": { "zip": { "pf": 0.9 } } }),
        ] {
            let merged = merged_equipment_config(&raw_load_spec("Plug Loads"), &overrides)
                .unwrap_or_else(|err| panic!("{overrides}: {err}"));
            assert_eq!(merged.zip.map(|zip| zip.pf), Some(0.9), "{overrides}");
        }
        for (source, overrides) in [
            ("Plug Loads", json!({ "Plug Loads": { "equipment_id": 3 } })),
            ("all", json!({ "all": { "equipment_id": 3 } })),
        ] {
            let err = merged_equipment_config(&raw_load_spec("Plug Loads"), &overrides)
                .expect_err("ids are the dwelling's");
            assert!(
                matches!(&err, HaresError::InvalidEquipmentParameter { key, .. } if key == "equipment_id")
                    && err.to_string().contains(&format!("'{source}' override")),
                "{err}"
            );
        }
    }

    /// An override may add a parameter the resolver left out: the usage
    /// multiplier and the zone.
    #[test]
    fn an_override_adds_a_parameter_the_resolver_left_out() {
        let spec = raw_load_spec("Plug Loads");
        assert!(!spec.parameters.contains_key("usage_multiplier"));
        assert!(!spec.parameters.contains_key("zone_id"));
        let merged = merged_equipment_config(
            &spec,
            &json!({ "Plug Loads": { "usage_multiplier": 1.5, "zone_id": 2 } }),
        )
        .expect("both are parameters the load reads");
        assert_eq!(merged.get_f64("usage_multiplier"), Some(1.5));
        assert_eq!(merged.get_f64("zone_id"), Some(2.0));
    }

    /// A parameter a load reads, given a value no config value holds (an
    /// object, a null, a list with a non-number), is rejected by name rather
    /// than read as absent.
    #[test]
    fn a_parameter_value_no_config_holds_is_rejected() {
        for value in [json!({ "nested": 0.5 }), Value::Null, json!([1.0, "two"])] {
            for key in [
                "radiant_share_of_sensible",
                "month_multiplier_3",
                "usage_multiplier",
            ] {
                let overrides = json!({ "Plug Loads": { key: value.clone() } });
                assert_eq!(
                    rejected_key(&raw_load_spec("Plug Loads"), &overrides).as_deref(),
                    Some(key),
                    "{key} = {value}"
                );
            }
        }
    }

    /// The gas water heater reads `conversion_efficiency` ahead of the
    /// EF/UEF test-procedure fields, so an override of those could never
    /// apply on a config that carries the conversion efficiency: it is
    /// rejected naming `conversion_efficiency` instead of being accepted and
    /// silently ignored.
    #[test]
    fn shadowed_energy_factor_override_is_rejected() {
        let spec = typed_gas_water_heater_spec(Some(0.78));
        for (layer, overrides) in [
            (
                "own",
                json!({ "Gas Water Heater": { "energy_factor": 0.95 } }),
            ),
            ("wildcard", json!({ "all": { "energy_factor": 0.95 } })),
            (
                "own uef",
                json!({ "Gas Water Heater": { "uniform_energy_factor": 0.95 } }),
            ),
        ] {
            let err = merged_equipment_config(&spec, &overrides)
                .expect_err("the shadowed override is rejected");
            assert!(
                err.to_string().contains("conversion_efficiency"),
                "{layer}: the error names the field that shadows it, got: {err}"
            );
        }

        // Without the conversion efficiency the same override applies: the
        // EF field is the config's own then.
        let spec = typed_gas_water_heater_spec(None);
        let merged = merged_equipment_config(
            &spec,
            &json!({ "Gas Water Heater": { "energy_factor": 0.95 } }),
        )
        .expect("an override of a field the config reads without a shadow applies");
        let merged_data = match &merged.payload {
            hares_equipment::ConfigPayload::Typed { data, .. } => data.clone(),
            other => panic!("typed payload expected, got {other:?}"),
        };
        assert_eq!(
            merged_data.get("energy_factor"),
            Some(&json!(0.95)),
            "the override landed on the payload"
        );

        // The spec-level channel (a caller-built spec's typed_overrides)
        // rejects the same shadow the same way.
        let mut spec = typed_gas_water_heater_spec(Some(0.78));
        spec.typed_overrides
            .insert("energy_factor".to_string(), json!(0.95));
        let err = apply_spec_bag_to_typed_config(&mut spec)
            .expect_err("the spec-level shadowed override is rejected");
        assert!(
            err.to_string().contains("conversion_efficiency"),
            "the error names the field that shadows it, got: {err}"
        );
    }

    /// The tankless water heater reads `energy_factor` ahead of
    /// `uniform_energy_factor` (OCHRE's instantaneous branch takes either
    /// as the efficiency, EF first), so an override of the UEF could never
    /// apply on a config that carries an EF: it is rejected naming the
    /// field that shadows it, the gas tank's `conversion_efficiency` rule
    /// one water heater over. An EF override is the live channel and
    /// applies, and without an EF the UEF override applies.
    #[test]
    fn a_shadowed_tankless_uef_override_is_rejected() {
        let spec = typed_tankless_water_heater_spec(Some(0.82), None);
        for (layer, overrides) in [
            (
                "own",
                json!({ "Tankless Water Heater": { "uniform_energy_factor": 0.95 } }),
            ),
            (
                "wildcard",
                json!({ "all": { "uniform_energy_factor": 0.95 } }),
            ),
        ] {
            let err = merged_equipment_config(&spec, &overrides)
                .expect_err("the shadowed UEF override is rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("energy_factor"),
                "{layer}: the error names the field that shadows it, got: {msg}"
            );
            assert!(
                msg.contains("uniform_energy_factor"),
                "{layer}: the error names the field the override asked for, got: {msg}"
            );
        }

        let payload_value =
            |merged: &hares_equipment::EquipmentConfig, key: &str| match &merged.payload {
                hares_equipment::ConfigPayload::Typed { data, .. } => data.get(key).cloned(),
                other => panic!("typed payload expected, got {other:?}"),
            };

        let merged = merged_equipment_config(
            &spec,
            &json!({ "Tankless Water Heater": { "energy_factor": 0.95 } }),
        )
        .expect("an override of the live channel applies");
        assert_eq!(
            payload_value(&merged, "energy_factor"),
            Some(json!(0.95)),
            "the EF override landed on the payload"
        );

        let spec = typed_tankless_water_heater_spec(None, Some(0.95));
        let merged = merged_equipment_config(
            &spec,
            &json!({ "Tankless Water Heater": { "uniform_energy_factor": 0.9 } }),
        )
        .expect("without an EF the UEF override applies");
        assert_eq!(
            payload_value(&merged, "uniform_energy_factor"),
            Some(json!(0.9)),
            "the UEF override landed on the payload"
        );

        // A null override names no value (it unsets the field), so it is
        // never shadowed: the merge accepts it and the payload's field is
        // null, which the init reads as absent.
        let merged = merged_equipment_config(
            &spec,
            &json!({ "Tankless Water Heater": { "uniform_energy_factor": null } }),
        )
        .expect("a null unsets the field: it names no value to shadow");
        assert_eq!(
            payload_value(&merged, "uniform_energy_factor"),
            Some(Value::Null),
            "the null landed as the field's unset"
        );

        // The spec-level channel (a caller-built spec's typed_overrides)
        // rejects the same shadow the same way.
        let mut spec = typed_tankless_water_heater_spec(Some(0.82), None);
        spec.typed_overrides
            .insert("uniform_energy_factor".to_string(), json!(0.95));
        let err = apply_spec_bag_to_typed_config(&mut spec)
            .expect_err("the spec-level shadowed UEF override is rejected");
        assert!(
            err.to_string().contains("energy_factor"),
            "the error names the field that shadows it, got: {err}"
        );
    }

    /// The reject reads the shadowing field's value the way the shadow
    /// removals read theirs: the layers' effective one, the own layer's
    /// last word (a null included) ahead of the wildcard's, the
    /// resolution's only where no layer names the field. An own-layer
    /// null on the EF unsets it, so the wildcard's UEF override beside
    /// it is the layered config's shape (no EF stands, the UEF the
    /// control's value) and must apply, not be refused by the
    /// resolution's EF that the null replaced.
    #[test]
    fn a_wildcard_uef_beside_an_own_layer_null_ef_applies() {
        let spec = typed_tankless_water_heater_spec(Some(0.82), None);
        let overrides = json!({
            "all": { "uniform_energy_factor": 0.95 },
            "Tankless Water Heater": { "energy_factor": null }
        });

        let merged = merged_equipment_config(&spec, &overrides).expect(
            "the own layer's null is the last word on the EF: the UEF override \
             is not shadowed by the value the null unsets",
        );
        let payload = match &merged.payload {
            hares_equipment::ConfigPayload::Typed { data, .. } => data.clone(),
            other => panic!("typed payload expected, got {other:?}"),
        };
        assert_eq!(
            payload.get("energy_factor"),
            Some(&Value::Null),
            "the own layer's null is the merged config's EF"
        );
        assert_eq!(
            payload.get("uniform_energy_factor"),
            Some(&json!(0.95)),
            "the wildcard's UEF override landed"
        );
    }

    /// The same composition inside one layer, and inside the spec's
    /// parameter bag: the layer's final word on the EF is the null, so
    /// the UEF override beside it applies whatever order the keys land
    /// in, on both spec-level channels.
    #[test]
    fn a_null_ef_beside_a_uef_override_in_one_layer_applies() {
        let payload_value =
            |merged: &hares_equipment::EquipmentConfig, key: &str| match &merged.payload {
                hares_equipment::ConfigPayload::Typed { data, .. } => data.get(key).cloned(),
                other => panic!("typed payload expected, got {other:?}"),
            };
        let overrides = json!({
            "Tankless Water Heater": {
                "energy_factor": null,
                "uniform_energy_factor": 0.95
            }
        });

        let spec = typed_tankless_water_heater_spec(Some(0.82), None);
        let merged = merged_equipment_config(&spec, &overrides)
            .expect("the layer's EF is null: the UEF override is not shadowed");
        assert_eq!(payload_value(&merged, "energy_factor"), Some(Value::Null));
        assert_eq!(
            payload_value(&merged, "uniform_energy_factor"),
            Some(json!(0.95))
        );

        // The spec's parameter bag is the one layer the bag channel
        // lands: the same composition through `typed_overrides`.
        let mut spec = typed_tankless_water_heater_spec(Some(0.82), None);
        spec.typed_overrides = overrides.as_object().expect("an object")["Tankless Water Heater"]
            .as_object()
            .expect("an object")
            .clone();
        apply_spec_bag_to_typed_config(&mut spec)
            .expect("the bag's EF null is the field's final word: the UEF lands beside it");
        let Some(typed) = &spec.typed_config else {
            panic!("the typed config exists");
        };
        let data = match &typed.payload {
            hares_equipment::ConfigPayload::Typed { data, .. } => data.clone(),
            other => panic!("typed payload expected, got {other:?}"),
        };
        assert_eq!(data.get("energy_factor"), Some(&Value::Null));
        assert_eq!(data.get("uniform_energy_factor"), Some(&json!(0.95)));
    }

    /// The efficiency chain's cross-layer shape: the rated field and its
    /// shadowed alternative arriving through different layers, in both
    /// arrangements. The layer maps sort their keys (the payload map is a
    /// BTreeMap, so a JSON text's key order is not an input), which leaves
    /// the layer walk as the one order the merge varies: the wildcard's
    /// keys land before the own entry's. Putting the shadowed field's
    /// override in the wildcard and the rated field in the own entry walks
    /// the pair in the reverse of the single-layer order, and the verdict
    /// is the single-layer verdict: the EF is the control's value wherever
    /// its layer sits, so the UEF override beside it is refused naming the
    /// EF. The mirror arrangement walks them in the natural order and is
    /// refused the same way.
    #[test]
    fn a_cross_layer_ef_shadows_the_other_layers_uef_override() {
        let spec = typed_tankless_water_heater_spec(Some(0.82), None);
        for (shape, overrides) in [
            (
                "the wildcard's UEF walked before the own entry's EF",
                json!({
                    "all": { "uniform_energy_factor": 0.95 },
                    "Tankless Water Heater": { "energy_factor": 0.9 }
                }),
            ),
            (
                "the wildcard's EF walked before the own entry's UEF",
                json!({
                    "all": { "energy_factor": 0.9 },
                    "Tankless Water Heater": { "uniform_energy_factor": 0.95 }
                }),
            ),
        ] {
            let err = merged_equipment_config(&spec, &overrides).expect_err(
                "the EF is the control's value in either layer order, so the UEF \
                 override beside it cannot apply",
            );
            let msg = err.to_string();
            assert!(
                msg.contains("energy_factor") && msg.contains("uniform_energy_factor"),
                "{shape}: the refusal names both fields, got: {msg}"
            );
        }

        // The layers' other arrangement, the own entry's EF unset and the
        // wildcard's UEF set, is the layered config's valid shape: pinned
        // by `a_wildcard_uef_beside_an_own_layer_null_ef_applies`.
    }

    /// The gas tank's shadowing field is the resolver's derived
    /// `conversion_efficiency`, and the reject reads it through the same
    /// effective-layer read: an own-layer null on the derived value
    /// unsets it, so the wildcard's EF override beside it applies and
    /// the init falls through to the EF the override set.
    #[test]
    fn a_wildcard_ef_beside_an_own_layer_null_conversion_efficiency_applies() {
        let spec = typed_gas_water_heater_spec(Some(0.78));
        let overrides = json!({
            "all": { "energy_factor": 0.95 },
            "Gas Water Heater": { "conversion_efficiency": null }
        });

        let merged = merged_equipment_config(&spec, &overrides).expect(
            "the own layer's null is the last word on the derived conversion \
             efficiency: the EF override is not shadowed by the value the null unsets",
        );
        let payload = match &merged.payload {
            hares_equipment::ConfigPayload::Typed { data, .. } => data.clone(),
            other => panic!("typed payload expected, got {other:?}"),
        };
        assert_eq!(
            payload.get("conversion_efficiency"),
            Some(&Value::Null),
            "the own layer's null is the merged config's conversion efficiency"
        );
        assert_eq!(
            payload.get("energy_factor"),
            Some(&json!(0.95)),
            "the wildcard's EF override landed"
        );
    }

    /// A typed spec of `type_name` carrying `data` and no bag overrides:
    /// the dwelling override channel is the only layer the merge tests
    /// below add.
    fn typed_payload_spec(type_name: &str, data: Map<String, Value>) -> hares_input::EquipmentSpec {
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: type_name.to_string(),
            fuel_type: FuelType::Electric,
            parameters: data.clone(),
            zip_params: None,
            typed_overrides: Map::new(),
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                type_name.to_string(),
                type_name.to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: type_name.to_string(),
                    version: 1,
                    data: Value::Object(data),
                },
            )),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    /// A two-speed multi-speed config with its rated scalars and, when
    /// `table` names one, that config's per-stage table. The central AC's
    /// two required scalars are always present so a payload the merge lets
    /// through is one the schema accepts: the refusal under test must be
    /// the merge's, not the schema's.
    fn multi_speed_spec(
        type_name: &str,
        scalars: &[(&str, f64)],
        table: Option<(&str, Value)>,
    ) -> hares_input::EquipmentSpec {
        let mut data = Map::new();
        data.insert("number_of_speeds".to_string(), json!(2));
        if type_name == "Central AC" {
            data.insert("capacity_w".to_string(), json!(8_000.0));
            data.insert("eir".to_string(), json!(0.33));
        }
        for (key, value) in scalars {
            data.insert(key.to_string(), json!(value));
        }
        if let Some((key, value)) = table {
            data.insert(key.to_string(), value);
        }
        typed_payload_spec(type_name, data)
    }

    fn typed_payload(merged: &hares_equipment::EquipmentConfig) -> Value {
        match &merged.payload {
            ConfigPayload::Typed { data, .. } => data.clone(),
            other => panic!("typed payload expected, got {other:?}"),
        }
    }

    /// One rated-scalar/stage-table pair of a multi-speed config: the
    /// scalar, its table, the resolved values of both, and the override's
    /// plausible value for the scalar.
    struct ScalarPair {
        scalar: &'static str,
        table: &'static str,
        resolved: f64,
        resolved_table: Value,
        override_value: f64,
    }

    /// The stage tables a multi-speed config carries are the channel its
    /// init builds the capacity and efficiency ladder from
    /// (`AirConditioner::init` reads `stage_capacities_w` and falls back to
    /// `capacity_w` only without it; `typed_stage_eir_overrides_base_eir`
    /// pins the EIR arm, and the heat pump's heater and cooler inits read
    /// their tables ahead of the scalars the same way). An override of the
    /// rated scalar on a table-carrying config is therefore an accepted
    /// value the unit never runs with: the merge refuses it naming the
    /// table, in the own layer, the wildcard and the spec's parameter bag,
    /// rather than accepting and dropping it.
    #[test]
    fn a_rated_scalar_override_beside_a_stage_table_is_refused() {
        // The values are the classes' plausible ones so a payload the merge
        // lets through at the parent is one the schema accepts: the red the
        // witness records is the merge's acceptance, not a schema error.
        let classes: [(&str, &[ScalarPair]); 3] = [
            (
                "Central AC",
                &[
                    ScalarPair {
                        scalar: "capacity_w",
                        table: "stage_capacities_w",
                        resolved: 8_000.0,
                        resolved_table: json!([4_000.0, 8_000.0]),
                        override_value: 12_000.0,
                    },
                    ScalarPair {
                        scalar: "eir",
                        table: "stage_eirs",
                        resolved: 0.33,
                        resolved_table: json!([0.3, 0.33]),
                        override_value: 0.4,
                    },
                    ScalarPair {
                        scalar: "shr",
                        table: "stage_shrs",
                        resolved: 0.75,
                        resolved_table: json!([0.7, 0.75]),
                        override_value: 0.9,
                    },
                ],
            ),
            (
                "ASHP Heater",
                &[
                    ScalarPair {
                        scalar: "heating_capacity_w",
                        table: "stage_heating_capacities_w",
                        resolved: 8_000.0,
                        resolved_table: json!([4_000.0, 8_000.0]),
                        override_value: 12_000.0,
                    },
                    ScalarPair {
                        scalar: "heating_eir",
                        table: "stage_heating_eirs",
                        resolved: 0.33,
                        resolved_table: json!([0.3, 0.33]),
                        override_value: 0.4,
                    },
                ],
            ),
            (
                "ASHP Cooler",
                &[
                    ScalarPair {
                        scalar: "cooling_capacity_w",
                        table: "stage_cooling_capacities_w",
                        resolved: 8_000.0,
                        resolved_table: json!([4_000.0, 8_000.0]),
                        override_value: 12_000.0,
                    },
                    ScalarPair {
                        scalar: "cooling_eir",
                        table: "stage_cooling_eirs",
                        resolved: 0.33,
                        resolved_table: json!([0.3, 0.33]),
                        override_value: 0.4,
                    },
                ],
            ),
        ];
        for (type_name, pairs) in classes {
            for pair in pairs {
                let scalar = pair.scalar;
                let table = pair.table;
                let override_value = json!(pair.override_value);
                let spec = multi_speed_spec(
                    type_name,
                    &[(scalar, pair.resolved)],
                    Some((table, pair.resolved_table.clone())),
                );
                for (layer, overrides) in [
                    (
                        "own",
                        json!({ (spec.name.clone()): { (scalar): override_value } }),
                    ),
                    ("wildcard", json!({ "all": { (scalar): override_value } })),
                ] {
                    let err = merged_equipment_config(&spec, &overrides).expect_err(
                        "the scalar is dead while the table stands: the merge must \
                         refuse it, not accept and drop it",
                    );
                    let msg = err.to_string();
                    assert!(
                        msg.contains(table) && msg.contains(scalar),
                        "{type_name} {layer}: the refusal names the scalar and the \
                         table that shadows it, got: {msg}"
                    );
                }

                // The spec's parameter bag is the other override channel:
                // the same scalar beside the same table is refused there.
                let mut bagged = multi_speed_spec(
                    type_name,
                    &[(scalar, pair.resolved)],
                    Some((table, pair.resolved_table.clone())),
                );
                bagged
                    .typed_overrides
                    .insert(scalar.to_string(), override_value);
                let err = apply_spec_bag_to_typed_config(&mut bagged)
                    .expect_err("the bag's scalar is shadowed by the table too");
                let msg = err.to_string();
                assert!(
                    msg.contains(table) && msg.contains(scalar),
                    "{type_name} bag: the refusal names the scalar and the table, \
                     got: {msg}"
                );
            }
        }
    }

    /// The stage arrays themselves are the live override channel: a table
    /// override lands per stage, the rated scalar is not derived from it
    /// (the init reads the table ahead of the scalar, so no second value is
    /// invented), and a layer that unsets the table with a null beside the
    /// scalar leaves the scalar the single-stage value the init's fallback
    /// reads.
    #[test]
    fn a_stage_table_override_lands_per_stage_and_a_null_table_frees_the_scalar() {
        let spec = multi_speed_spec(
            "Central AC",
            &[("capacity_w", 8_000.0), ("eir", 0.33)],
            Some(("stage_capacities_w", json!([4_000.0, 8_000.0]))),
        );

        let merged = merged_equipment_config(
            &spec,
            &json!({ "Central AC": { "stage_capacities_w": [3_000.0, 6_000.0] } }),
        )
        .expect("a table override is the live channel");
        let payload = typed_payload(&merged);
        assert_eq!(
            payload.get("stage_capacities_w"),
            Some(&json!([3_000.0, 6_000.0])),
            "the per-stage table is the overridden ladder"
        );
        assert_eq!(
            payload.get("capacity_w"),
            Some(&json!(8_000.0)),
            "the rated scalar keeps the resolution's value: the table is not \
             re-derived into it"
        );

        let merged = merged_equipment_config(
            &spec,
            &json!({
                "Central AC": { "stage_capacities_w": null, "capacity_w": 12_000.0 }
            }),
        )
        .expect("the layer unsets the table: the scalar is the control's value");
        let payload = typed_payload(&merged);
        assert_eq!(
            payload.get("stage_capacities_w"),
            Some(&Value::Null),
            "the layer's null is the table's last word"
        );
        assert_eq!(
            payload.get("capacity_w"),
            Some(&json!(12_000.0)),
            "the scalar override landed beside the unset table"
        );

        // The higher layer's null is the last word too: the wildcard sets
        // the table, the own layer unsets it, so the own layer's scalar
        // override is not refused by the table the null replaces.
        let merged = merged_equipment_config(
            &spec,
            &json!({
                "all": { "stage_capacities_w": [2_000.0, 7_000.0] },
                "Central AC": { "stage_capacities_w": null, "capacity_w": 12_000.0 }
            }),
        )
        .expect("the own layer's null is the table's last word");
        assert_eq!(
            typed_payload(&merged).get("capacity_w"),
            Some(&json!(12_000.0))
        );
    }

    fn typed_tankless_water_heater_spec(
        energy_factor: Option<f64>,
        uniform_energy_factor: Option<f64>,
    ) -> hares_input::EquipmentSpec {
        let cfg = hares_equipment::TanklessWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: None,
            fuel_type: FuelType::Gas,
            energy_factor,
            uniform_energy_factor,
            heating_capacity_w: Some(30_000.0),
            setpoint_c: Some(52.0),
            parasitic_power_w: None,
            performance_adjustment: None,
            inlet_temp_c: None,
            draw_flow_rate_kg_s: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            avg_water_draw_l_per_day: None,
            zone_type: None,
            min_flow_kg_s: None,
            min_flow_gpm: None,
            fixture_delivery_temp_c: None,
        };
        let typed = hares_equipment::EquipmentConfig::from_typed(
            "Tankless Water Heater".to_string(),
            "Tankless Water Heater".to_string(),
            cfg,
        )
        .expect("the config is well-formed");
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Tankless Water Heater".to_string(),
            fuel_type: FuelType::Gas,
            parameters: serde_json::Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(typed),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    fn typed_gas_water_heater_spec(
        conversion_efficiency: Option<f64>,
    ) -> hares_input::EquipmentSpec {
        let cfg = hares_equipment::GasWaterHeaterConfig {
            equipment_id: None,
            zone_id: Some(1),
            loop_id: None,
            fuel_type: FuelType::Gas,
            tank_volume_m3: Some(0.151),
            tank_height_m: None,
            energy_factor: Some(0.6),
            uniform_energy_factor: None,
            heating_capacity_w: Some(4_500.0),
            ua_w_per_k: Some(2.5),
            setpoint_c: Some(52.0),
            deadband_c: None,
            max_tank_temp_c: None,
            initial_tank_temp_c: None,
            tank_nodes: None,
            avg_water_draw_l_per_day: None,
            draw_flow_rate_kg_s: None,
            draw_flow_rate_source: None,
            mains_temp_c_source: None,
            appliance_draw_flow_rate_source: None,
            pilot_power_w: None,
            flue_loss_fraction: None,
            skin_loss_fraction: None,
            ignition_type: None,
            performance_adjustment: None,
            zone_type: None,
            first_hour_rating_m3: None,
            jacket_r_value_m2_k_w: None,
            conversion_efficiency,
            fixture_delivery_temp_c: None,
            hot_draw_temp_c: None,
            pilot_fraction_to_tank: None,
            fan_power_w: None,
        };
        let typed = hares_equipment::EquipmentConfig::from_typed(
            "Gas Water Heater".to_string(),
            "Gas Water Heater".to_string(),
            cfg,
        )
        .expect("the config is well-formed");
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: "Gas Water Heater".to_string(),
            fuel_type: FuelType::Gas,
            parameters: serde_json::Map::new(),
            zip_params: None,
            typed_overrides: serde_json::Map::new(),
            typed_config: Some(typed),
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        }
    }

    /// The HPXML spelling of a fraction in an override replaces the resolved
    /// fraction; both spellings in one layer are an error.
    #[test]
    fn an_hpxml_gain_spelling_replaces_the_resolved_fraction() {
        let merged = merged_equipment_config(
            &raw_load_spec("Plug Loads"),
            &json!({ "all": { "frac_latent": 0.1 }, "Plug Loads": { "frac_sensible": 0.3 } }),
        )
        .expect("both spellings are read");
        assert_eq!(merged.get_f64("sensible_gain_fraction"), Some(0.3));
        assert_eq!(merged.get_f64("latent_gain_fraction"), Some(0.1));
        let err = merged_equipment_config(
            &raw_load_spec("Plug Loads"),
            &json!({ "Plug Loads": { "frac_sensible": 0.3, "sensible_gain_fraction": 0.2 } }),
        )
        .expect_err("one fraction twice");
        assert!(
            matches!(&err, HaresError::InvalidEquipmentParameter { key, .. } if key == "frac_sensible"),
            "{err}"
        );
    }

    /// The spec of one row's class: the typed classes carry the minimal
    /// typed payload their deserialisation accepts (the removed-key walk
    /// runs before it and fails first), the raw classes the parameter
    /// bag.
    fn override_test_spec(class: &str) -> hares_input::EquipmentSpec {
        let base = hares_input::EquipmentSpec {
            distribution_system_idref: None,
            instance_name: None,
            name: class.to_string(),
            fuel_type: FuelType::Electric,
            parameters: Map::new(),
            typed_overrides: Map::new(),
            zip_params: None,
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
            electrical_bus_id: None,
            hvac_sequence_rank: None,
            hvac_cooling_sequence_rank: None,
            hvac_is_backup: false,
            zone_key: None,
            head_zone_keys: Vec::new(),
        };
        let typed_payload = match class {
            "PV" => json!({"capacity_w": 5000.0, "tilt_deg": 30.0, "azimuth_deg": 180.0}),
            "Battery" => {
                json!({"capacity_j": 48600000.0, "max_charge_w": 5000.0, "max_discharge_w": 5000.0})
            }
            "EV" => json!({"capacity_j": 270000000.0, "max_charging_power_w": 7200.0}),
            "Gas Generator" => json!({"rated_power_w": 10000.0, "eta_electric": 0.3}),
            "Air Conditioner" => json!({"capacity_w": 10000.0, "eir": 0.3}),
            "Room AC" => json!({"capacity_w": 3500.0, "eir": 0.3}),
            "ASHP Cooler" => json!({"capacity_w": 10000.0, "eir": 0.3}),
            _ => {
                return raw_load_spec(class);
            }
        };
        hares_input::EquipmentSpec {
            distribution_system_idref: None,
            typed_config: Some(hares_equipment::EquipmentConfig::with_payload(
                "test".to_string(),
                class.to_string(),
                hares_equipment::ConfigPayload::Typed {
                    type_name: class.to_string(),
                    version: 1,
                    data: typed_payload,
                },
            )),
            ..base
        }
    }

    /// Every removed equipment key the unit move adds to the table: the
    /// merge with the old key path set fails naming the row's
    /// replacement, under the class's own override key and under the
    /// wildcard alike. The pattern rows write a phase number; the array
    /// row writes inside arrays[1]; the payload rows write inside the
    /// JSON string.
    #[test]
    fn removed_equipment_key_names_its_replacement() {
        let rows: &[(&str, serde_json::Value, &str)] = &[
            ("PV", json!({"capacity_kw": 1.0}), "PvConfig.capacity_w (W)"),
            (
                "PV",
                json!({"inverter_capacity_kw": 1.0}),
                "PvConfig.inverter_capacity_w (W)",
            ),
            (
                "PV",
                json!({"arrays": [{}, {"capacity_kw": 1.0}]}),
                "PvConfig.arrays[].capacity_w (W)",
            ),
            (
                "Battery",
                json!({"capacity_kwh": 1.0}),
                "BatteryConfig.capacity_j (J)",
            ),
            (
                "Battery",
                json!({"max_charge_kw": 1.0}),
                "BatteryConfig.max_charge_w (W)",
            ),
            (
                "Battery",
                json!({"max_discharge_kw": 1.0}),
                "BatteryConfig.max_discharge_w (W)",
            ),
            (
                "Battery",
                json!({"inverter_capacity_kva": 1.0}),
                "BatteryConfig.inverter_capacity_va (VA)",
            ),
            (
                "Battery",
                json!({"bms_mode": "{\"SelfConsumption\": {\"min_soc\": 0.1, \"max_soc\": 0.95, \"solar_only_charging\": false, \"surplus_deadband_kw\": 1.0}}"}),
                "BatteryConfig.bms_mode.SelfConsumption.surplus_deadband_w (W)",
            ),
            (
                "Battery",
                json!({"bms_mode": {"SelfConsumption": {"min_soc": 0.1, "max_soc": 0.95, "solar_only_charging": false, "surplus_deadband_kw": 1.0}}}),
                "BatteryConfig.bms_mode.SelfConsumption.surplus_deadband_w (W)",
            ),
            (
                "EV",
                json!({"charging_strategy": {"V2G": {"min_soc": 0.3, "max_export_kw": 1.0, "price_threshold": 0.25}}}),
                "EvConfig.charging_strategy.V2G.max_export_w (W)",
            ),
            (
                "EV",
                json!({"capacity_kwh": 1.0}),
                "EvConfig.capacity_j (J)",
            ),
            (
                "EV",
                json!({"max_charging_kw": 1.0}),
                "EvConfig.max_charging_power_w (W)",
            ),
            (
                "EV",
                json!({"max_charging_power_kw": 1.0}),
                "EvConfig.max_charging_power_w (W)",
            ),
            (
                "EV",
                json!({"v2l_max_discharge_kw": 1.0}),
                "EvConfig.v2l_max_discharge_w (W)",
            ),
            (
                "EV",
                json!({"v2g_max_discharge_kw": 1.0}),
                "EvConfig.v2g_max_discharge_w (W)",
            ),
            (
                "EV",
                json!({"power_limit_kw": 1.0}),
                "EvConfig.power_limit_w (W)",
            ),
            (
                "EV",
                json!({"fuel_economy_kwh_per_mi": 1.0}),
                "EvConfig.fuel_economy_j_per_m (J/m)",
            ),
            (
                "EV",
                json!({"charger_capacity_kva": 1.0}),
                "EvConfig.charger_capacity_va (VA)",
            ),
            (
                "EV",
                json!({"charging_strategy": "{\"V2G\": {\"min_soc\": 0.3, \"max_export_kw\": 1.0, \"price_threshold\": 0.25}}"}),
                "EvConfig.charging_strategy.V2G.max_export_w (W)",
            ),
            (
                "EV",
                json!({"charging_strategy": "{\"SolarSurplus\": {\"min_charge_rate_kw\": 1.0}}"}),
                "EvConfig.charging_strategy.SolarSurplus.min_charge_rate_w (W)",
            ),
            (
                "Gas Generator",
                json!({"rated_power_kw": 1.0}),
                "GeneratorConfig.rated_power_w (W)",
            ),
            (
                "Gas Generator",
                json!({"capacity_min_kw": 1.0}),
                "GeneratorConfig.capacity_min_w (W)",
            ),
            (
                "Gas Generator",
                json!({"grid_import_limit_kw": 1.0}),
                "GeneratorConfig.grid_import_limit_w (W)",
            ),
            (
                "Gas Generator",
                json!({"export_limit_kw": 1.0}),
                "GeneratorConfig.export_limit_w (W)",
            ),
            (
                "Gas Generator",
                json!({"delta_kw_per_s": 1.0}),
                "GeneratorConfig.delta_w_per_s (W/s)",
            ),
            (
                "Air Conditioner",
                json!({"crankcase_heater_kw": 1.0}),
                "CentralAirConditionerConfig.crankcase_heater_w (W)",
            ),
            (
                "Room AC",
                json!({"crankcase_heater_kw": 1.0}),
                "RoomAcConfig.crankcase_heater_w (W)",
            ),
            (
                "ASHP Cooler",
                json!({"crankcase_heater_kw": 1.0}),
                "HeatPumpCoolerConfig.crankcase_heater_w (W)",
            ),
            (
                "EventBasedLoad",
                json!({"active_power_kw": 1.0}),
                "EventBasedLoad.active_power_w (W)",
            ),
            (
                "EventBasedLoad",
                json!({"phase_2_power_kw": 1.0, "phase_len": 4}),
                "EventBasedLoad.phase_<n>_power_w (W)",
            ),
            (
                "EventBasedLoad",
                json!({"cycle_phase_2_power_kw": 1.0, "phase_len": 4}),
                "EventBasedLoad.cycle_phase_<n>_power_w (W)",
            ),
            (
                "EventBasedLoad",
                json!({"event_power_kw_series": [1.0, 0.0]}),
                "EventBasedLoad.event_power_w_series (W)",
            ),
            (
                "Clothes Washer",
                json!({"active_power_kw": 1.0}),
                "WetAppliance.active_power_w (W)",
            ),
            (
                "Clothes Washer",
                json!({"phase_2_power_kw": 1.0}),
                "WetAppliance.phase_<n>_power_w (W)",
            ),
            (
                "Clothes Washer",
                json!({"cycle_phase_2_power_kw": 1.0}),
                "WetAppliance.cycle_phase_<n>_power_w (W)",
            ),
            (
                "Lighting",
                json!({"power_constant_kw": 1.0}),
                "ScheduledLoad.power_constant_w (W)",
            ),
            (
                "Lighting",
                json!({"power_profile_max_kw": 1.0}),
                "ScheduledLoad.power_profile_max_w (W)",
            ),
        ];
        let mut failures = Vec::new();
        for (class, old_payload, replacement) in rows {
            let spec = override_test_spec(class);
            for layer in [
                json!({ class.to_string(): old_payload.clone() }),
                json!({ "all": old_payload }),
            ] {
                let error = match merged_equipment_config(&spec, &layer) {
                    Err(error) => error,
                    Ok(_) => {
                        failures.push(format!(
                            "{class} {old_payload}: the old key must fail the merge"
                        ));
                        continue;
                    }
                };
                let message = error.to_string();
                if !message.contains(*replacement) {
                    failures.push(format!(
                        "{class}: the error must name the replacement {replacement:?}, got: {message}"
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "every removed key must name its replacement:\n{}",
            failures.join("\n")
        );
    }

    /// The unit move's payload spellings survive the walk: the new keys
    /// (`surplus_deadband_w`, `max_export_w`, `min_charge_rate_w`) merge
    /// without error.
    #[test]
    fn si_payload_keys_merge_cleanly() {
        let mode = serde_json::to_string(&hares_types::BmsMode::SelfConsumption {
            min_soc: 0.1,
            max_soc: 0.95,
            solar_only_charging: false,
            surplus_deadband_w: 500.0,
        })
        .unwrap();
        merged_equipment_config(
            &override_test_spec("Battery"),
            &json!({"Battery": {"bms_mode": mode}}),
        )
        .expect("the SI deadband spelling merges");

        let strategy = serde_json::to_string(&hares_types::ChargingStrategy::SolarSurplus {
            min_charge_rate_w: 1400.0,
            departure_schedule: Vec::new(),
        })
        .unwrap();
        merged_equipment_config(
            &override_test_spec("EV"),
            &json!({"EV": {"charging_strategy": strategy}}),
        )
        .expect("the SI strategy spelling merges");

        // The typed object spelling merges too: the deserializer
        // canonicalizes a `bms_mode` object the same as its JSON-string
        // spelling.
        merged_equipment_config(
            &override_test_spec("Battery"),
            &json!({"Battery": {"bms_mode": {"SelfConsumption": {
                "min_soc": 0.1,
                "max_soc": 0.95,
                "solar_only_charging": false,
                "surplus_deadband_w": 500.0,
            }}}}),
        )
        .expect("the typed object spelling merges");
    }

    // ── Same-zone fail-closed conversion ───────────────────────────────

    fn test_zone(zone_type: ZoneType) -> Zone {
        let mut zone = zone_for_legacy_type(&zone_type);
        zone.floor_area_m2 = Some(50.0);
        zone.volume_m3 = Some(120.0);
        zone
    }

    fn same_zone_wall(
        id: &str,
        zone: ZoneType,
        lut_boundary_name: Option<&str>,
        material_layers: Vec<hares_input::hpxml::MaterialLayer>,
    ) -> Boundary {
        Boundary {
            exterior_override: None,
            id: id.to_string(),
            boundary_type: BoundaryType::Wall,
            area_m2: 20.0,
            azimuth_deg: None,
            assembly_r_value_m2_k_w: None,
            r_value_layers_m2_k_w: Vec::new(),
            interior: legacy_zone_ref(&zone),
            exterior: legacy_zone_ref(&zone),
            material_layers,
            framing_factor: None,
            construction_type: None,
            finish_type: None,
            insulation_details: None,
            has_radiant_barrier: false,
            solar_absorptance: None,
            emittance: None,
            tilt_deg: Some(90.0),
            lut_boundary_name: lut_boundary_name.map(str::to_string),
            partition_finish: None,
            conductive_door_link: None,
            floor_or_ceiling: None,
            perimeter_m: None,
            perimeter_insulation_r_m2_k_w: None,
            foundation_depth_m: None,
            slab_spec: None,
            foundation_wall_spec: None,
            subsurface_area_m2: 0.0,
        }
    }

    /// A same-zone opaque boundary whose LUT name does not resolve must fail
    /// closed, naming the boundary: the silent empty layer stack dropped its
    /// thermal mass without a trace.
    #[test]
    fn same_zone_opaque_boundary_without_a_resolved_name_fails_closed() {
        let building = hares_input::Building {
            boundaries: vec![same_zone_wall(
                "party-attic-wall",
                ZoneType::Attic,
                None,
                Vec::new(),
            )],
            ..minimal_building(vec![test_zone(ZoneType::Attic)], Vec::new())
        };
        let store = load_defaults_store();
        let err = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect_err("a same-zone opaque boundary with no resolved construction must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("party-attic-wall"),
            "the error must name the boundary, got: {msg}"
        );
    }

    /// A same-zone opaque boundary whose resolved LUT name misses the
    /// construction table must fail closed, naming both the boundary and the
    /// name.
    #[test]
    fn same_zone_opaque_boundary_with_a_lut_lookup_miss_fails_closed() {
        let building = hares_input::Building {
            boundaries: vec![same_zone_wall(
                "party-garage-wall",
                ZoneType::Garage,
                Some("Adjacent Garage Wall"),
                Vec::new(),
            )],
            ..minimal_building(vec![test_zone(ZoneType::Garage)], Vec::new())
        };
        let store = load_defaults_store();
        let err = building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect_err("a same-zone opaque boundary whose LUT lookup misses must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("party-garage-wall") && msg.contains("Adjacent Garage Wall"),
            "the error must name the boundary and the missing construction, got: {msg}"
        );
    }

    /// A same-zone opaque boundary with explicit material layers takes the
    /// material-layer path and is exempt from the LUT fail-closure.
    #[test]
    fn same_zone_opaque_boundary_with_explicit_layers_is_exempt() {
        let layers = vec![hares_input::hpxml::MaterialLayer {
            thickness_m: 0.1,
            conductivity_w_m_k: 0.5,
            density_kg_m3: 800.0,
            specific_heat_j_kg_k: 900.0,
        }];
        let building = hares_input::Building {
            boundaries: vec![same_zone_wall(
                "party-attic-wall",
                ZoneType::Attic,
                None,
                layers,
            )],
            ..minimal_building(vec![test_zone(ZoneType::Attic)], Vec::new())
        };
        let store = load_defaults_store();
        building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("explicit material layers are exempt from the same-zone fail-closure");
    }

    /// A non-default partition finish needs the loaded `Interior Wall,Standard`
    /// rows to derive its faces and core: with no envelope LUT the conversion
    /// must fail closed naming the boundary rather than drop the partition's
    /// thermal mass.
    #[test]
    fn partition_finish_without_an_envelope_lut_fails_closed() {
        let mut wall = same_zone_wall(
            "interior_wall",
            ZoneType::Conditioned,
            Some("Interior Wall"),
            Vec::new(),
        );
        wall.partition_finish = Some(hares_input::hpxml::PartitionWallFinish::BareStud);
        let building = hares_input::Building {
            boundaries: vec![wall],
            ..minimal_building(vec![test_zone(ZoneType::Conditioned)], Vec::new())
        };
        let err = building_to_boundary_inputs(
            &building,
            1,
            &hares_input::DefaultsStore::empty(),
            2.0,
            10.0,
            10.0,
        )
        .expect_err("a non-default partition finish with no envelope LUT must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("interior_wall"),
            "the error must name the boundary, got: {msg}"
        );
    }

    /// A same-zone fenestration boundary takes its own U-factor path and is
    /// exempt from the same-zone LUT fail-closure.
    #[test]
    fn same_zone_window_is_exempt_from_the_lut_fail_closure() {
        let building = hares_input::Building {
            boundaries: vec![Boundary {
                exterior_override: None,
                id: "interior-window".to_string(),
                boundary_type: BoundaryType::Window,
                area_m2: 4.0,
                azimuth_deg: None,
                assembly_r_value_m2_k_w: None,
                r_value_layers_m2_k_w: Vec::new(),
                interior: hares_types::ZoneRef::modelled("conditioned"),
                exterior: hares_types::ZoneRef::modelled("conditioned"),
                material_layers: Vec::new(),
                framing_factor: None,
                construction_type: None,
                finish_type: None,
                insulation_details: None,
                has_radiant_barrier: false,
                solar_absorptance: None,
                emittance: None,
                tilt_deg: Some(90.0),
                lut_boundary_name: None,
                partition_finish: None,
                conductive_door_link: None,
                floor_or_ceiling: None,
                perimeter_m: None,
                perimeter_insulation_r_m2_k_w: None,
                foundation_depth_m: None,
                slab_spec: None,
                foundation_wall_spec: None,
                subsurface_area_m2: 0.0,
            }],
            windows: vec![Window {
                id: "interior-window".to_string(),
                area_m2: 4.0,
                azimuth_deg: None,
                u_factor_w_m2_k: Some(3.0),
                shgc: Some(0.6),
                interior_shading_fraction: 1.0,
                winter_shading_fraction: 1.0,
                fraction_operable: 0.0,
                exterior_shading_summer: 1.0,
                exterior_shading_winter: 1.0,
                attached_to_wall_id: None,
                height: None,
                overhang: None,
            }],
            ..minimal_building(vec![test_zone(ZoneType::Conditioned)], Vec::new())
        };
        let store = load_defaults_store();
        building_to_boundary_inputs(&building, 1, &store, 2.0, 10.0, 10.0)
            .expect("a same-zone window takes its U-factor path, not the LUT fail-closure");
    }

    /// The garage party-wall fixture with Wall1's exterior adjacency changed
    /// from outside to another housing unit, so Wall1 becomes an adiabatic
    /// garage party wall.
    fn garage_party_wall_building() -> hares_input::Building {
        let base = std::fs::read_to_string(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/hpxml/ochre_samples/base-enclosure-garage.xml"),
        )
        .expect("the garage fixture reads");
        let anchor = "<SystemIdentifier id='Wall1'/>\n            \
                      <ExteriorAdjacentTo>outside</ExteriorAdjacentTo>\n            \
                      <InteriorAdjacentTo>garage</InteriorAdjacentTo>";
        assert_eq!(
            base.matches(anchor).count(),
            1,
            "the garage party-wall anchor must match exactly one wall"
        );
        let edited = base.replacen(
            anchor,
            "<SystemIdentifier id='Wall1'/>\n            \
             <ExteriorAdjacentTo>other housing unit</ExteriorAdjacentTo>\n            \
             <InteriorAdjacentTo>garage</InteriorAdjacentTo>",
            1,
        );
        hares_input::hpxml::building::parse_building(&edited)
            .expect("the edited garage fixture parses")
    }

    /// The shipped defaults carry no `Adjacent Garage Wall` construction, so
    /// the garage party wall must fail closed naming the boundary and the
    /// missing construction.
    #[test]
    fn garage_party_wall_fails_closed_without_backing_rows() {
        let building = garage_party_wall_building();
        let n_zones = building.zones.len();
        let store = load_defaults_store();
        let err = building_to_boundary_inputs(&building, n_zones, &store, 2.0, 10.0, 10.0)
            .expect_err("the shipped defaults carry no Adjacent Garage Wall construction");
        let msg = err.to_string();
        assert!(
            msg.contains("Wall1") && msg.contains("Adjacent Garage Wall"),
            "the error must name the boundary and the missing construction, got: {msg}"
        );
    }

    /// A defaults overlay that supplies the `Adjacent Garage Wall` backing
    /// rows resolves the garage party wall.
    #[cfg(unix)]
    #[test]
    fn garage_party_wall_resolves_with_backing_rows() {
        let building = garage_party_wall_building();
        let n_zones = building.zones.len();
        let (_dir, store) = defaults_store_with_garage_party_backing();
        building_to_boundary_inputs(&building, n_zones, &store, 2.0, 10.0, 10.0)
            .expect("the overlay's Adjacent Garage Wall rows back the party wall");
    }

    /// A defaults store whose envelope LUT carries the `Adjacent Garage Wall`
    /// rows the shipped tree deliberately omits. The tree symlinks every
    /// shipped file and replaces the two envelope CSVs with copies carrying
    /// the missing rows, so the load reads the real tables.
    #[cfg(unix)]
    fn defaults_store_with_garage_party_backing() -> (tempfile::TempDir, hares_input::DefaultsStore)
    {
        use std::os::unix::fs::symlink;

        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../python/hares/defaults");
        let dir = tempfile::tempdir().expect("temp dir");
        for entry in std::fs::read_dir(&base).expect("the defaults tree reads") {
            let entry = entry.expect("entry");
            if entry.file_name().to_str() == Some("envelope") {
                continue;
            }
            symlink(entry.path(), dir.path().join(entry.file_name()))
                .expect("symlink the defaults entry");
        }
        let envelope = dir.path().join("envelope");
        std::fs::create_dir(&envelope).expect("create the envelope dir");
        for entry in std::fs::read_dir(base.join("envelope")).expect("the envelope dir reads") {
            let entry = entry.expect("entry");
            let name = entry.file_name();
            let src = entry.path();
            match name.to_str() {
                Some("Envelope Boundary Types.csv") => {
                    let mut content =
                        std::fs::read_to_string(&src).expect("the boundary types CSV reads");
                    content.push_str(
                        "Adjacent Garage Wall,WoodStud,,WoodStud,,res3.1_national_300 - \
                         bldg0000007,0.4648516039\n",
                    );
                    std::fs::write(envelope.join(&name), content)
                        .expect("the boundary types CSV writes");
                }
                Some("Envelope Materials.csv") => {
                    let mut content =
                        std::fs::read_to_string(&src).expect("the materials CSV reads");
                    content.push_str(
                        "Adjacent Garage Wall,WoodStud,,,,OSB SHEATHING 0.5 IN.,0.0127,0.115,512.64,,0.11,7.905278413,,1214.23\n\
                         Adjacent Garage Wall,WoodStud,,,,WALL STUD AND CAVITY,0.1397,0.506894,139.054,,0.2756,22.7328606,,1170.238\n\
                         Adjacent Garage Wall,WoodStud,,,,GYPSUM BOARD,0.0127,0.16,801,,0.07923,8.51861898,,837.4\n",
                    );
                    std::fs::write(envelope.join(&name), content)
                        .expect("the materials CSV writes");
                }
                _ => {
                    symlink(&src, envelope.join(&name)).expect("symlink the envelope entry");
                }
            }
        }
        let store = hares_input::DefaultsStore::load(dir.path()).expect("the custom defaults load");
        (dir, store)
    }

    /// The three shipped `Interior Wall,Standard` rows as the boundary
    /// conversion receives them from `Envelope Materials.csv`.
    fn interior_wall_rows() -> Vec<hares_input::PrecomputedLayer> {
        vec![
            hares_input::PrecomputedLayer {
                resistance_m2_k_w: 0.07923,
                capacitance_kj_m2_k: 8.51861898,
                thickness_m: Some(0.0127),
            },
            hares_input::PrecomputedLayer {
                resistance_m2_k_w: 0.2269,
                capacitance_kj_m2_k: 8.94424135,
                thickness_m: Some(0.0889),
            },
            hares_input::PrecomputedLayer {
                resistance_m2_k_w: 0.07923,
                capacitance_kj_m2_k: 8.51861898,
                thickness_m: Some(0.0127),
            },
        ]
    }

    #[test]
    fn partition_finish_bare_stud_keeps_the_core_row() {
        let derived = derive_partition_finish_layers(
            "interior_wall",
            hares_input::hpxml::PartitionWallFinish::BareStud,
            &interior_wall_rows(),
        )
        .expect("the bare-stud finish derives");
        assert_eq!(derived.len(), 1);
        assert_eq!(derived[0].resistance_m2_k_w.to_bits(), 0.2269_f64.to_bits());
        assert_eq!(
            derived[0].capacitance_kj_m2_k.to_bits(),
            8.94424135_f64.to_bits()
        );
    }

    #[test]
    fn partition_finish_gypsum_scales_both_faces_to_the_declared_thickness() {
        let derived = derive_partition_finish_layers(
            "interior_wall",
            hares_input::hpxml::PartitionWallFinish::GypsumBoard {
                thickness_m: 0.0254,
            },
            &interior_wall_rows(),
        )
        .expect("the gypsum finish derives");
        assert_eq!(derived.len(), 3);
        for idx in [0, 2] {
            assert_eq!(
                derived[idx].resistance_m2_k_w.to_bits(),
                (0.07923_f64 * 2.0).to_bits()
            );
            assert_eq!(
                derived[idx].capacitance_kj_m2_k.to_bits(),
                (8.51861898_f64 * 2.0).to_bits()
            );
        }
        assert_eq!(derived[1].resistance_m2_k_w.to_bits(), 0.2269_f64.to_bits());
        assert_eq!(
            derived[1].capacitance_kj_m2_k.to_bits(),
            8.94424135_f64.to_bits()
        );
    }

    #[test]
    fn partition_finish_rejects_rows_that_are_not_the_face_core_face_stack() {
        let err = derive_partition_finish_layers(
            "interior_wall",
            hares_input::hpxml::PartitionWallFinish::BareStud,
            &interior_wall_rows()[..2],
        )
        .expect_err("a two-layer row must fail closed");
        assert!(
            matches!(err, HaresError::Dwelling(msg) if msg.contains("interior_wall")),
            "the error must name the boundary"
        );
    }

    #[test]
    fn partition_finish_rejects_a_face_without_a_usable_thickness() {
        let mut rows = interior_wall_rows();
        rows[0].thickness_m = None;
        let err = derive_partition_finish_layers(
            "interior_wall",
            hares_input::hpxml::PartitionWallFinish::GypsumBoard {
                thickness_m: 0.0254,
            },
            &rows,
        )
        .expect_err("a face without a thickness must fail closed");
        assert!(
            matches!(err, HaresError::Dwelling(msg) if msg.contains("interior_wall")),
            "the error must name the boundary"
        );
    }

    #[test]
    fn partition_finish_rejects_scaling_overflow() {
        let err = derive_partition_finish_layers(
            "interior_wall",
            hares_input::hpxml::PartitionWallFinish::GypsumBoard {
                thickness_m: f64::MAX,
            },
            &interior_wall_rows(),
        )
        .expect_err("an overflowing declared thickness must fail closed");
        assert!(
            matches!(err, HaresError::Dwelling(msg) if msg.contains("interior_wall")),
            "the error must name the boundary"
        );
    }

    // ── instance-qualified override layers ─────────────────────────────

    /// Give a spec an instance-qualified name, the key an instance layer
    /// targets.
    fn named(mut spec: hares_input::EquipmentSpec, instance: &str) -> hares_input::EquipmentSpec {
        spec.instance_name = Some(instance.to_string());
        spec
    }

    fn pv_spec() -> hares_input::EquipmentSpec {
        override_test_spec("PV")
    }

    fn battery_spec() -> hares_input::EquipmentSpec {
        override_test_spec("Battery")
    }

    /// The class and instance layers compose over the wildcard for scalar
    /// fields and the reserved sidecars, and the reserved equipment id is
    /// rejected citing the effective instance name and the instance source.
    #[test]
    fn typed_instance_precedence_and_reserved_sidecars() {
        let spec = named(pv_spec(), "PV #2");
        let overrides = json!({
            "all": {"capacity_w": 1000.0},
            "PV": {"capacity_w": 2000.0, "zip": {"pf": 0.9}},
            "PV #2": {"capacity_w": 3000.0, "electrical_bus_id": 3}
        });
        let merged = merged_equipment_config(&spec, &overrides).expect("the instance layer wins");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("PV");
        assert_eq!(
            cfg.capacity_w, 3000.0,
            "instance beats class beats wildcard"
        );
        assert_eq!(merged.electrical_bus_id, hares_types::BusId(3));
        assert_eq!(
            merged.zip.as_ref().map(|zip| zip.pf),
            Some(0.9),
            "the class zip reaches the instance that does not override it"
        );

        // A sibling with no instance layer takes the class value.
        let sibling = named(pv_spec(), "PV #1");
        let merged = merged_equipment_config(&sibling, &overrides).expect("the class wins");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("PV");
        assert_eq!(cfg.capacity_w, 2000.0);
        assert_eq!(merged.electrical_bus_id, hares_types::BusId::MAIN);

        // Field-wise zip: the instance overrides one coefficient and keeps
        // the class's others.
        let overrides = json!({
            "PV": {"zip": {"pf": 0.9, "zp": 1.0}},
            "PV #2": {"zip": {"pf": 0.95}}
        });
        let merged = merged_equipment_config(&spec, &overrides).expect("field-wise zip");
        let zip = merged.zip.expect("a zip row");
        assert_eq!(zip.pf, 0.95);
        assert_eq!(zip.zp, 1.0);

        let err = merged_equipment_config(&spec, &json!({"PV #2": {"equipment_id": 99}}))
            .expect_err("ids are the dwelling's");
        assert!(
            matches!(
                &err,
                HaresError::InvalidEquipmentParameter { equipment, key, .. }
                    if equipment == "PV #2" && key == "equipment_id"
            ),
            "{err}"
        );
        assert!(err.to_string().contains("'PV #2' override"), "{err}");
    }

    /// A tagged enum variant change across layers replaces the object whole
    /// and the merged payload still deserializes; a same-variant patch
    /// deep-merges; a nested external variant switches without disturbing
    /// its surrounding fields.
    #[test]
    fn typed_instance_tagged_variants_switch_and_patch() {
        // PV shading: internally tagged `model`.
        let overrides = json!({
            "PV": {"shading": {"model": "fixed", "annual_fraction": 0.1}},
            "PV #2": {"shading": {"model": "none"}}
        });
        let merged = merged_equipment_config(&named(pv_spec(), "PV #2"), &overrides)
            .expect("the variant switch validates");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("PV");
        assert_eq!(cfg.shading, Some(hares_equipment::PvShadingConfig::None {}));

        let merged = merged_equipment_config(&named(pv_spec(), "PV #1"), &overrides)
            .expect("the sibling keeps the class variant");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("PV");
        assert_eq!(
            cfg.shading,
            Some(hares_equipment::PvShadingConfig::Fixed {
                annual_fraction: 0.1
            })
        );

        // A same-variant patch deep-merges over the class's fields.
        let overrides = json!({
            "PV": {"shading": {"model": "fixed", "annual_fraction": 0.1}},
            "PV #2": {"shading": {"annual_fraction": 0.4}}
        });
        let merged = merged_equipment_config(&named(pv_spec(), "PV #2"), &overrides)
            .expect("the same-variant patch validates");
        let cfg = merged
            .require_typed::<hares_equipment::PvConfig>("PV")
            .expect("PV");
        assert_eq!(
            cfg.shading,
            Some(hares_equipment::PvShadingConfig::Fixed {
                annual_fraction: 0.4
            })
        );

        // Battery bms_mode: externally tagged object.
        let overrides = json!({
            "Battery": {"bms_mode": {"SelfConsumption": {
                "min_soc": 0.1, "max_soc": 0.9, "solar_only_charging": false
            }}},
            "Battery #2": {"bms_mode": {"BackupReserve": {
                "target_soc": 0.5, "charge_from_grid": true, "charge_rate_fraction": 0.3
            }}}
        });
        let mode = battery_mode(&named(battery_spec(), "Battery #2"), &overrides);
        assert!(
            matches!(mode, hares_types::BmsMode::BackupReserve { .. }),
            "{mode:?}"
        );

        // A same-variant patch keeps the class's sibling fields.
        let overrides = json!({
            "Battery": {"bms_mode": {"SelfConsumption": {
                "min_soc": 0.1, "max_soc": 0.9, "solar_only_charging": false
            }}},
            "Battery #2": {"bms_mode": {"SelfConsumption": {"min_soc": 0.3}}}
        });
        let mode = battery_mode(&named(battery_spec(), "Battery #2"), &overrides);
        match mode {
            hares_types::BmsMode::SelfConsumption {
                min_soc, max_soc, ..
            } => {
                assert_eq!(min_soc, 0.3);
                assert_eq!(max_soc, 0.9);
            }
            other => panic!("expected SelfConsumption, got {other:?}"),
        }

        // Nested base_mode switches whole while the surrounding
        // DemandResponse fields survive.
        let overrides = json!({
            "Battery": {"bms_mode": {"DemandResponse": {
                "base_mode": {"SelfConsumption": {
                    "min_soc": 0.1, "max_soc": 0.9, "solar_only_charging": false
                }},
                "dr_discharge_rate": 0.8,
                "min_soc_during_dr": 0.2
            }}},
            "Battery #2": {"bms_mode": {"DemandResponse": {
                "base_mode": {"BackupReserve": {
                    "target_soc": 0.5, "charge_from_grid": true, "charge_rate_fraction": 0.3
                }}
            }}}
        });
        let mode = battery_mode(&named(battery_spec(), "Battery #2"), &overrides);
        match mode {
            hares_types::BmsMode::DemandResponse {
                base_mode,
                dr_discharge_rate,
                min_soc_during_dr,
                ..
            } => {
                assert!(matches!(
                    *base_mode,
                    hares_types::BmsMode::BackupReserve { .. }
                ));
                assert_eq!(dr_discharge_rate, 0.8);
                assert_eq!(min_soc_during_dr, 0.2);
            }
            other => panic!("expected DemandResponse, got {other:?}"),
        }
    }

    fn battery_mode(spec: &hares_input::EquipmentSpec, overrides: &Value) -> hares_types::BmsMode {
        let merged = merged_equipment_config(spec, overrides).expect("the battery merge");
        let cfg = merged
            .require_typed::<hares_equipment::BatteryConfig>("Battery")
            .expect("Battery");
        serde_json::from_str(cfg.bms_mode.as_deref().expect("a mode"))
            .expect("the canonical mode JSON decodes")
    }

    /// A malformed externally tagged instance control remains malformed
    /// through the merge and fails real battery validation with the unit's
    /// identity instead of being normalized into a valid mode.
    #[test]
    fn malformed_instance_bms_mode_fails_battery_validation() {
        for malformed in [
            json!({
                "SelfConsumption": {
                    "min_soc": 0.2, "max_soc": 0.9, "solar_only_charging": false
                },
                "BackupReserve": {
                    "target_soc": 0.5, "charge_from_grid": true,
                    "charge_rate_fraction": 0.3
                }
            }),
            json!({}),
        ] {
            let spec = named(battery_spec(), "Battery #2");
            let overrides = json!({
                "Battery": {"bms_mode": {"SelfConsumption": {
                    "min_soc": 0.1, "max_soc": 0.9, "solar_only_charging": false
                }}},
                "Battery #2": {"bms_mode": malformed}
            });
            let err = super::validate_battery_controls(&[spec], &overrides, "battery.xml")
                .expect_err("an externally tagged enum must have exactly one variant");
            let message = err.to_string();
            assert!(message.contains("Battery #2"), "{message}");
            assert!(message.contains("bms_mode"), "{message}");
        }
    }

    /// Raw-load instance layers compose numbered parameters with the cycle
    /// count in either direction and from the wildcard, an instance-only
    /// override applies with no class layer, and an unknown raw key is
    /// rejected citing the instance name and source.
    #[test]
    fn raw_instance_layers_compose_numbered_parameters() {
        let spec = named(raw_load_spec("Dishwasher"), "Dishwasher #2");

        // An instance-only override applies with no class layer present.
        let merged = merged_equipment_config(
            &spec,
            &json!({"Dishwasher #2": {"phase_len": 5, "phase_4_power_w": 500.0}}),
        )
        .expect("an instance-only override applies");
        assert_eq!(merged.get_f64("phase_4_power_w"), Some(500.0));

        // The numbered parameter and the count compose across layers in
        // either direction.
        let class_count = json!({
            "Dishwasher": {"phase_len": 5},
            "Dishwasher #2": {"phase_4_power_w": 500.0}
        });
        let merged = merged_equipment_config(&spec, &class_count)
            .expect("the class count and instance phase compose");
        assert_eq!(merged.get_f64("phase_4_power_w"), Some(500.0));
        let instance_count = json!({
            "Dishwasher": {"phase_4_power_w": 500.0},
            "Dishwasher #2": {"phase_len": 5}
        });
        let merged = merged_equipment_config(&spec, &instance_count)
            .expect("the instance count and class phase compose");
        assert_eq!(merged.get_f64("phase_4_power_w"), Some(500.0));

        // A wildcard numbered parameter is admitted when the instance layer
        // gives the load a long enough cycle.
        let wildcard = json!({
            "all": {"phase_4_power_w": 700.0},
            "Dishwasher #2": {"phase_len": 5}
        });
        let merged =
            merged_equipment_config(&spec, &wildcard).expect("the instance lengthens the cycle");
        assert_eq!(merged.get_f64("phase_4_power_w"), Some(700.0));
        validate_wildcard_override(&wildcard, &[&spec])
            .expect("the instance's phase_len vouches for the wildcard key");

        // An unknown raw key is rejected citing the effective instance name
        // and the actual source layer.
        let err =
            merged_equipment_config(&spec, &json!({"Dishwasher #2": {"phase_9_power_w": 1.0}}))
                .expect_err("no such parameter");
        assert!(
            matches!(
                &err,
                HaresError::InvalidEquipmentParameter { equipment, key, .. }
                    if equipment == "Dishwasher #2" && key == "phase_9_power_w"
            ),
            "{err}"
        );
        assert!(
            err.to_string().contains("'Dishwasher #2' override"),
            "{err}"
        );
    }

    /// A higher-layer setpoint source supersedes a lower-layer constant, an
    /// unrelated instance key inherits the class constant, and an instance
    /// null unsets the constant without falling through.
    #[test]
    fn instance_setpoint_source_supersedes_class_constant() {
        let spec = named(gas_furnace_spec(), "Gas Furnace #2");
        let overrides = json!({
            "Gas Furnace": {"setpoint": {"heating_setpoint_c": 21.0}},
            "Gas Furnace #2": {"setpoint": {"heating_setpoint_source": {
                "kind": "column_ref", "col_idx": 5, "boundary": "Clamp"
            }}}
        });
        let root = overrides.as_object().expect("object");
        let layers = hares_input::hpxml::override_layers_for_spec(root, &spec).expect("layers");
        assert_eq!(
            override_constant_setpoint_value(layers, "heating"),
            None,
            "the instance source supersedes the class constant"
        );
        let merged = merged_equipment_config(&spec, &overrides).expect("the merge");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("furnace");
        assert!(cfg.setpoint.heating_setpoint_source.is_some());
        assert_eq!(cfg.setpoint.heating_setpoint_c, None);

        // An instance override of an unrelated setpoint key inherits the
        // class constant.
        let inherit = json!({
            "Gas Furnace": {"setpoint": {"heating_setpoint_c": 21.0}},
            "Gas Furnace #2": {"setpoint": {"cooling_setpoint_c": 24.0}}
        });
        let root = inherit.as_object().expect("object");
        let layers = hares_input::hpxml::override_layers_for_spec(root, &spec).expect("layers");
        assert_eq!(
            override_constant_setpoint_value(layers, "heating"),
            Some(21.0)
        );

        // An instance null unsets the constant without falling through.
        let unset = json!({
            "Gas Furnace": {"setpoint": {"heating_setpoint_c": 21.0}},
            "Gas Furnace #2": {"setpoint": {"heating_setpoint_c": null}}
        });
        let root = unset.as_object().expect("object");
        let layers = hares_input::hpxml::override_layers_for_spec(root, &spec).expect("layers");
        assert_eq!(override_constant_setpoint_value(layers, "heating"), None);
        let merged = merged_equipment_config(&spec, &unset).expect("the merge");
        let cfg = merged
            .require_typed::<GasFurnaceConfig>("Gas Furnace")
            .expect("furnace");
        assert_eq!(cfg.setpoint.heating_setpoint_c, None);
    }

    /// An instance null unsets the efficiency used by the flue rule rather
    /// than exposing the class override or the high-efficiency base payload.
    /// Its sibling still takes the class value.
    #[test]
    fn instance_null_efficiency_is_terminal_for_flue_default() {
        let high_efficiency_spec = |instance: &str| {
            let mut spec = named(gas_furnace_spec(), instance);
            spec.parameters.insert("afue".to_string(), json!(0.95));
            let typed = spec.typed_config.as_mut().expect("typed furnace");
            let ConfigPayload::Typed { data, .. } = &mut typed.payload else {
                unreachable!()
            };
            data["afue"] = json!(0.95);
            spec
        };
        let building = minimal_building(vec![test_zone(ZoneType::Conditioned)], Vec::new());
        let env = env_with_humidity_zone(1, 0.008);
        let overrides = json!({
            "Gas Furnace": {"afue": 0.96},
            "Gas Furnace #2": {"afue": null}
        });

        assert!(
            super::flue_or_chimney_in_conditioned_space(
                &env,
                &building,
                &[high_efficiency_spec("Gas Furnace #2")],
                &overrides,
            )
            .expect("the flue rule resolves"),
            "the instance null leaves no effective efficiency, so the default is true"
        );
        assert!(
            !super::flue_or_chimney_in_conditioned_space(
                &env,
                &building,
                &[high_efficiency_spec("Gas Furnace #1")],
                &overrides,
            )
            .expect("the sibling's flue rule resolves"),
            "the sibling takes the class's high efficiency"
        );

        // The spec-level channel lands the same terminal null on an optional
        // efficiency while its raw bag retains the pre-override value. The
        // flue rule must not resurrect that stale value.
        let mut spec_level = typed_gas_water_heater_spec(None);
        spec_level
            .parameters
            .insert("energy_factor".to_string(), json!(0.9));
        spec_level
            .parameters
            .insert("uniform_energy_factor".to_string(), json!(0.5));
        let ConfigPayload::Typed { data, .. } = &mut spec_level
            .typed_config
            .as_mut()
            .expect("typed water heater")
            .payload
        else {
            unreachable!()
        };
        data["energy_factor"] = json!(0.9);
        data["uniform_energy_factor"] = json!(0.5);
        spec_level
            .typed_overrides
            .insert("energy_factor".to_string(), Value::Null);
        apply_spec_bag_to_typed_config(&mut spec_level).expect("the spec-level null lands");
        let merged = merged_equipment_config(&spec_level, &json!({})).expect("the config merges");
        let cfg = merged
            .require_typed::<hares_equipment::GasWaterHeaterConfig>("Gas Water Heater")
            .expect("the typed water heater reads");
        assert_eq!(
            cfg.energy_factor, None,
            "the spec-level null unsets the efficiency the equipment reads"
        );
        assert_eq!(
            cfg.uniform_energy_factor,
            Some(0.5),
            "a valid UEF remains for equipment initialization"
        );
        assert!(
            super::flue_or_chimney_in_conditioned_space(
                &env,
                &building,
                &[spec_level],
                &json!({}),
            )
            .expect("the spec-level flue rule resolves"),
            "the spec-level null exposes the low UEF, so the default is true"
        );
    }

    /// A spec-level null zone follows the same conditioned-space default as
    /// equipment initialization instead of resurrecting the raw bag's zone.
    #[test]
    fn spec_level_null_zone_uses_conditioned_default_for_flue() {
        let mut spec = gas_furnace_spec();
        spec.parameters.insert("zone_id".to_string(), json!(2));
        let ConfigPayload::Typed { data, .. } =
            &mut spec.typed_config.as_mut().expect("typed furnace").payload
        else {
            unreachable!()
        };
        data["zone_id"] = json!(2);
        spec.typed_overrides
            .insert("zone_id".to_string(), Value::Null);
        apply_spec_bag_to_typed_config(&mut spec).expect("the spec-level null lands");

        let building = minimal_building(
            vec![test_zone(ZoneType::Conditioned), test_zone(ZoneType::Attic)],
            Vec::new(),
        );
        let mut env = env_with_humidity_zone(1, 0.008);
        env.zones.push(hares_types::ZoneState {
            id: hares_types::ZoneId(2),
            temperature_c: 5.0,
            humidity_ratio: 0.005,
            volume_m3: 100.0,
        });
        assert!(
            super::flue_or_chimney_in_conditioned_space(&env, &building, &[spec], &json!({}))
                .expect("the flue rule resolves"),
            "the null zone takes the conditioned default, so the low AFUE sets the flag"
        );
    }

    /// Removed-key and shadow rules read the final three-tier layers: an
    /// instance-keyed removed key resolves the class's config type and cites
    /// the instance source, and a higher layer's null frees an override the
    /// shadowing field would otherwise refuse.
    #[test]
    fn instance_removed_keys_and_shadow_rules_use_final_layers() {
        let err = merged_equipment_config(
            &named(pv_spec(), "PV #2"),
            &json!({"PV #2": {"capacity_kw": 5.0}}),
        )
        .expect_err("a removed key fails");
        let msg = err.to_string();
        assert!(msg.contains("PV #2"), "{msg}");
        assert!(msg.contains("PvConfig.capacity_w"), "{msg}");
        assert!(msg.contains("(PV #2)"), "{msg}");

        // The water-heater efficiency shadow reads the final layers.
        let spec = named(
            typed_gas_water_heater_spec(Some(0.78)),
            "Gas Water Heater #2",
        );
        let err = merged_equipment_config(
            &spec,
            &json!({"Gas Water Heater #2": {"energy_factor": 0.95}}),
        )
        .expect_err("the shadowed efficiency fails");
        assert!(err.to_string().contains("conversion_efficiency"), "{err}");

        let merged = merged_equipment_config(
            &spec,
            &json!({
                "Gas Water Heater": {"conversion_efficiency": null},
                "Gas Water Heater #2": {"energy_factor": 0.95}
            }),
        )
        .expect("the class null frees the instance override");
        assert_eq!(
            typed_payload(&merged).get("energy_factor"),
            Some(&json!(0.95))
        );

        // The multi-speed stage table shadows the rated scalar across
        // layers too, and a higher layer's null frees the scalar.
        let ac = named(
            multi_speed_spec(
                "Central AC",
                &[("capacity_w", 8_000.0)],
                Some(("stage_capacities_w", json!([4_000.0, 8_000.0]))),
            ),
            "Central AC #2",
        );
        let err = merged_equipment_config(&ac, &json!({"Central AC #2": {"capacity_w": 12_000.0}}))
            .expect_err("the stage table shadows the scalar");
        let msg = err.to_string();
        assert!(
            msg.contains("stage_capacities_w") && msg.contains("capacity_w"),
            "{msg}"
        );

        let merged = merged_equipment_config(
            &ac,
            &json!({
                "Central AC": {"stage_capacities_w": null},
                "Central AC #2": {"capacity_w": 12_000.0}
            }),
        )
        .expect("the class null frees the scalar");
        assert_eq!(
            typed_payload(&merged).get("capacity_w"),
            Some(&json!(12_000.0))
        );
    }

    /// Target validation accepts class, instance, and custom names, and
    /// fails closed with a sorted, deduplicated target list on unknown,
    /// unhandled, ambiguous, duplicate, and reserved-key collisions.
    #[test]
    fn override_target_validation_is_sorted_deduplicated_and_unambiguous() {
        let population = |entries: &[(&str, Option<&str>)]| -> Vec<hares_input::EquipmentSpec> {
            entries
                .iter()
                .map(|(class, instance)| match instance {
                    Some(instance) => named(raw_load_spec(class), instance),
                    None => raw_load_spec(class),
                })
                .collect()
        };
        let two_pv = population(&[("PV", Some("PV #1")), ("PV", Some("PV #2"))]);

        validate_equipment_override_keys(&json!({"PV": {}, "PV #2": {}}), &two_pv, &["Occupancy"])
            .expect("class and instance keys are valid");

        let custom = population(&[("Battery", Some("Garage Battery"))]);
        validate_equipment_override_keys(
            &json!({"Battery": {}, "Garage Battery": {}}),
            &custom,
            &["Occupancy"],
        )
        .expect("a custom instance name is a target");

        // A single-instance spec's `Name #1` is not a target: it has no
        // distinct instance name.
        let single_pv = population(&[("PV", None)]);
        let err =
            validate_equipment_override_keys(&json!({"PV #1": {}}), &single_pv, &["Occupancy"])
                .expect_err("PV #1 is not a target on a single-PV home");
        assert!(
            err.to_string()
                .contains("unknown equipment override key 'PV #1'"),
            "{err}"
        );

        // An unknown ordinal lists the valid targets sorted and deduplicated.
        let err = validate_equipment_override_keys(&json!({"PV #3": {}}), &two_pv, &["Occupancy"])
            .expect_err("PV #3 is not a target");
        assert!(err.to_string().contains("PV, PV #1, PV #2"), "{err}");

        // A SystemIdentifier-shaped key is unknown.
        let err =
            validate_equipment_override_keys(&json!({"ReproEV1": {}}), &two_pv, &["Occupancy"])
                .expect_err("a SystemIdentifier is not a target");
        assert!(err.to_string().contains("SystemIdentifier"), "{err}");

        // A spec handled outside the override path is rejected with the
        // reason, for the class and for its instance.
        let with_occupancy = population(&[("PV", None), ("Occupancy", None)]);
        let err = validate_equipment_override_keys(
            &json!({"Occupancy": {}}),
            &with_occupancy,
            &["Occupancy"],
        )
        .expect_err("Occupancy is handled outside the registry");
        assert!(err.to_string().contains("cannot be overridden"), "{err}");
        let occupancy_instance = population(&[("Occupancy", Some("Occupancy #1"))]);
        let err = validate_equipment_override_keys(
            &json!({"Occupancy #1": {}}),
            &occupancy_instance,
            &["Occupancy"],
        )
        .expect_err("an Occupancy instance is handled outside too");
        assert!(err.to_string().contains("cannot be overridden"), "{err}");

        // A class and an instance that share a name are ambiguous.
        let collided = population(&[
            ("PV", Some("PV #1")),
            ("PV", Some("PV #2")),
            ("Battery", Some("PV")),
        ]);
        let err = validate_equipment_override_keys(&json!({"PV": {}}), &collided, &["Occupancy"])
            .expect_err("the class name and an instance name collide");
        assert!(err.to_string().contains("ambiguous"), "{err}");

        // Duplicate instance names are ambiguous.
        let duplicated = population(&[("PV", Some("PV #1")), ("PV", Some("PV #1"))]);
        let err =
            validate_equipment_override_keys(&json!({"PV #1": {}}), &duplicated, &["Occupancy"])
                .expect_err("a duplicate instance name is ambiguous");
        assert!(err.to_string().contains("ambiguous"), "{err}");

        // Reserved keys colliding with class or instance names are ambiguous.
        for reserved in ["all", "*", "envelope", "natural_ventilation"] {
            for reserved_name in [
                population(&[(reserved, None)]),
                population(&[("PV", Some(reserved))]),
            ] {
                let err = validate_equipment_override_keys(
                    &json!({reserved: {}}),
                    &reserved_name,
                    &["Occupancy"],
                )
                .expect_err("a reserved key collides with the equipment name");
                assert!(err.to_string().contains("reserved"), "{err}");
            }
        }

        // An instance may not take a name reserved for the unhandled channel.
        let unhandled_collision = population(&[("PV", Some("Occupancy"))]);
        let err = validate_equipment_override_keys(
            &json!({"Occupancy": {}}),
            &unhandled_collision,
            &["Occupancy"],
        )
        .expect_err("the instance name collides with the unhandled class");
        assert!(err.to_string().contains("ambiguous"), "{err}");

        // Reserved keys with no colliding equipment pass.
        validate_equipment_override_keys(
            &json!({"all": {}, "envelope": {}, "natural_ventilation": {}}),
            &two_pv,
            &["Occupancy"],
        )
        .expect("reserved keys without collisions pass");
    }
}
