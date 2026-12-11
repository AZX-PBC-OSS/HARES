//! Read-only stage-table inspection of a resolved DX equipment spec.
//!
//! [`HvacStageTable`] is the composition-resolved view of a direct-expansion
//! equipment spec: the rating-derived stage ladder, the resolved curve set,
//! the speed-control mode, and the cycling coefficient. The dwelling
//! surfaces it before a build (on the blueprint builder and the frozen
//! blueprint) and after autosizing (on the built dwelling), so a caller can
//! inspect what the defaults store and the resolver produced without
//! reaching into the raw parameter bag.
//!
//! The extraction reads the same parameter vocabulary
//! [`resolve_dx_spec_with_defaults`](crate::resolve_dx_spec_with_defaults)
//! and the HPXML resolver write, so the pre-build and post-autosize surfaces
//! cannot disagree about the ladder, the curves, or the mode. When the
//! resolution attached no stage table to a mini-split, the extraction
//! derives the runtime equipment's shared fallback ladder rather than
//! reporting an absent one.

use hares_equipment::HvacCurveSetConfig;
use hares_equipment::hvac::SpeedControlMode;
use hares_equipment::hvac::heat_pump::mini_split_fallback_capacity_ratios;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::hpxml::resolve_hvac::{
    DxAxis, extract_stage_values, is_mini_split_spec, measured_capacity_table_is_authoritative,
    speed_control_mode_from_params,
};
use crate::hvac_rating::HvacRating;

/// The resolved stage table of one DX equipment spec.
///
/// The field names mirror the inspection surface the Python bindings expose.
/// The fields the published mapping marks optional are omitted from the
/// serialized form when absent; `stage_capacities_w`, `stage_eirs` and
/// `autosize` always serialize, matching the mapping's required keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HvacStageTable {
    /// The absolute per-stage capacities in watts. `None` while the capacity is
    /// still deferred to autosizing. A resolved single-speed scalar is a
    /// one-entry ladder. Always serialized (as `null` when absent), matching
    /// the published inspection mapping.
    #[serde(default)]
    pub stage_capacities_w: Option<Vec<f64>>,
    /// The per-stage capacity ratios the rating resolved, relative to the
    /// unit's rated capacity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_capacity_ratios: Option<Vec<f64>>,
    /// The per-stage energy input ratios, empty when the unit carries no
    /// explicit ladder.
    #[serde(default)]
    pub stage_eirs: Vec<f64>,
    /// The per-stage sensible heat ratios, cooling equipment only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_shrs: Option<Vec<f64>>,
    /// The resolved typed curve set, when the unit carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curves: Option<HvacCurveSetConfig>,
    /// The declared speed-control mode, when the caller stated one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_control_mode: Option<SpeedControlMode>,
    /// The ISO 16358-1 cycling degradation coefficient, when a fixed-speed
    /// `CSPF` rating set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plf_cd: Option<f64>,
    /// The caller-declared rating, when the spec carried one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<HvacRating>,
    /// Whether the unit's capacity was deferred to autosizing. `true` on the
    /// pre-build surface while [`Self::stage_capacities_w`] is `None`, and
    /// still `true` after a build whose autosizing filled the ladder.
    pub autosize: bool,
}

impl HvacStageTable {
    /// Extract the stage table from a resolved DX spec, deriving `autosize`
    /// from the spec's own flag. Returns `None` for a spec the
    /// composition-time resolver does not own.
    #[must_use]
    pub fn from_spec(spec: &crate::EquipmentSpec) -> Option<Self> {
        let autosize = declares_autosize(spec);
        let mut table = Self::from_spec_with_autosize(spec, autosize)?;
        if autosize {
            // A scalar capacity may remain beside the deferral flag (the
            // Python constructor permits that shape), but autosizing will
            // overwrite it. It is not a resolved pre-build absolute ladder.
            table.stage_capacities_w = None;
        }
        Some(table)
    }

    /// Extract the stage table from a resolved DX spec with `autosize`
    /// supplied by the caller.
    ///
    /// The built dwelling retains the flag its blueprint spec declared
    /// before autosizing removed it, so its post-autosize table still
    /// reports that the capacity was deferred.
    #[must_use]
    pub fn from_spec_with_autosize(spec: &crate::EquipmentSpec, autosize: bool) -> Option<Self> {
        let axis = DxAxis::for_equipment(&spec.name)?;
        let params = &spec.parameters;
        let stage_capacity_ratios = extract_stage_values(params, axis.stage_ratio_key())
            .or_else(|| fallback_stage_capacity_ratios(spec, axis));
        let stage_eirs = extract_stage_values(params, axis.stage_eir_key()).unwrap_or_default();
        let stage_shrs = (!axis.is_heating())
            .then(|| extract_stage_values(params, "shr"))
            .flatten();
        // The same absolute-ladder reconstruction the typed-config builders
        // run, so an autosized rebuild's ladder matches an up-front resolve
        // bit for bit (`ratio * rated`, the resolver's own multiplication).
        let rated_capacity_w = params.get(axis.capacity_key()).and_then(Value::as_f64);
        let absolute = extract_stage_values(params, axis.stage_capacity_key());
        // A one-capacity mini-split heater is not a complete measured ladder:
        // the runtime expands it, so the ratios just derived must reconstruct
        // the absolute stages here too instead of the scalar winning again.
        let expand_single_capacity = absolute.is_some()
            && !measured_capacity_table_is_authoritative(params, axis)
            && stage_capacity_ratios.is_some();
        let mut stage_capacities_w = if expand_single_capacity {
            None
        } else {
            absolute
        }
        .or_else(|| {
            stage_capacity_ratios
                .as_ref()
                .zip(rated_capacity_w)
                .map(|(ratios, rated)| ratios.iter().map(|ratio| ratio * rated).collect())
        });
        if stage_capacities_w.is_none() && !is_mini_split_spec(spec) {
            // Every non-mini-split runtime falls back to its scalar capacity
            // when no measured or rating-derived ladder exists, even if a
            // caller left a contradictory legacy speed count beside it.
            stage_capacities_w = rated_capacity_w.map(|capacity| vec![capacity]);
        }
        let curves = curves_from_params(params);
        let speed_control_mode = speed_control_mode_from_params(params, axis.is_heating());
        let plf_cd = params.get("plf_cd").and_then(Value::as_f64);
        let rating = rating_from_params(params);
        Some(Self {
            stage_capacities_w,
            stage_capacity_ratios,
            stage_eirs,
            stage_shrs,
            curves,
            speed_control_mode,
            plf_cd,
            rating,
            autosize,
        })
    }
}

/// Whether a DX spec declares its capacity deferred to autosizing.
///
/// The flag is present only before the build's autosizing runs; the built
/// dwelling captures it from the blueprint spec so its table can still
/// report the deferral.
#[must_use]
pub fn declares_autosize(spec: &crate::EquipmentSpec) -> bool {
    DxAxis::for_equipment(&spec.name).is_some_and(|axis| {
        spec.parameters
            .get(axis.autosize_key())
            .and_then(Value::as_bool)
            == Some(true)
    })
}

/// The mini-split fallback capacity ratios the runtime equipment builds when
/// the resolution attached no stage table, or `None` for a spec the fallback
/// does not cover.
///
/// A mini-split whose rating kind has no stage-table match expands its rated
/// capacity through [`mini_split_fallback_capacity_ratios`]. The inspection
/// surface reads the same shared ladder, so the reported ratios and absolute
/// capacities match the assembled unit. Every other class keeps its single
/// scalar stage.
fn fallback_stage_capacity_ratios(spec: &crate::EquipmentSpec, axis: DxAxis) -> Option<Vec<f64>> {
    let params = &spec.parameters;
    if !is_mini_split_spec(spec) {
        return None;
    }
    // A measured table with two or more stages is authoritative on both axes,
    // and every measured cooling table is authoritative. A one-capacity
    // mini-split heater is different: its runtime expands that rated capacity
    // into this same fallback ladder, so inspection must expand it too.
    if measured_capacity_table_is_authoritative(params, axis) {
        return None;
    }
    let declared_stage_count = speed_control_mode_from_params(params, axis.is_heating())
        .and_then(SpeedControlMode::declared_stage_count);
    let min_compressor_fraction = params
        .get("min_compressor_fraction")
        .and_then(Value::as_f64);
    Some(mini_split_fallback_capacity_ratios(
        axis.is_heating(),
        declared_stage_count,
        min_compressor_fraction,
    ))
}

/// The resolved typed curve set the resolver wrote, when the unit carries
/// one.
///
/// The payload is deserialized strictly: a malformed object fails loudly
/// rather than silently dropping the curve set. The composition resolver
/// validates the payload before storing the spec, so this parse cannot fail
/// for a spec that reached a blueprint through either the HPXML or the
/// programmatic path.
fn curves_from_params(params: &Map<String, Value>) -> Option<HvacCurveSetConfig> {
    let value = params.get("curves")?;
    if value.is_null() {
        return None;
    }
    Some(
        serde_json::from_value(value.clone()).expect(
            "the composition resolver validates the curves payload before storing the spec",
        ),
    )
}

/// The caller-declared rating, when the spec carried one. The resolver
/// validates the payload before folding it into the efficiency keys.
fn rating_from_params(params: &Map<String, Value>) -> Option<HvacRating> {
    let value = params.get("rating")?;
    if value.is_null() {
        return None;
    }
    Some(
        serde_json::from_value(value.clone())
            .expect("the composition resolver validates the rating payload before folding it"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use hares_types::FuelType;
    use serde_json::json;

    fn spec(name: &str, params: Map<String, Value>) -> crate::EquipmentSpec {
        crate::EquipmentSpec {
            name: name.to_string(),
            instance_name: None,
            fuel_type: FuelType::Electric,
            parameters: params,
            typed_overrides: Map::new(),
            zip_params: None,
            typed_config: None,
            system_id: None,
            related_hvac_idref: None,
            primary_role: None,
            heating_setpoint_source: None,
            cooling_setpoint_source: None,
        }
    }

    /// A unit the composition-time resolver does not own has no stage table.
    #[test]
    fn non_dx_equipment_has_no_stage_table() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        assert!(HvacStageTable::from_spec(&spec("Gas Furnace", params)).is_none());
    }

    /// A fully populated multi-speed spec reports its rating, mode, cycling
    /// coefficient, curves, and ladder.
    #[test]
    fn from_spec_reports_the_resolved_fields() {
        let curves = json!({
            "stages": [{
                "capacity_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                "eir_ft": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            }]
        });
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_capacity_w_stage_0".to_string(), json!(12_000.0));
        params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
        params.insert("cooling_eir_stage_0".to_string(), json!(0.25));
        params.insert("cooling_eir_stage_1".to_string(), json!(0.3));
        params.insert("shr_0".to_string(), json!(0.71));
        params.insert("shr_1".to_string(), json!(0.82));
        params.insert("speed_control_mode".to_string(), json!("two_speed"));
        params.insert("plf_cd".to_string(), json!(0.25));
        params.insert("rating".to_string(), json!({"kind": "SEER", "value": 16.0}));
        params.insert("curves".to_string(), curves.clone());

        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("a DX spec has a stage table");
        assert_eq!(table.stage_capacities_w, Some(vec![12_000.0, 24_000.0]));
        assert_eq!(table.stage_capacity_ratios, None, "no ratio channel here");
        assert_eq!(table.stage_eirs, vec![0.25, 0.3]);
        assert_eq!(table.stage_shrs, Some(vec![0.71, 0.82]));
        assert_eq!(
            table.speed_control_mode,
            Some(SpeedControlMode::TwoSpeedSetpoint),
            "the cooling two-speed token maps to the setpoint mode"
        );
        assert_eq!(table.plf_cd, Some(0.25));
        assert_eq!(
            table.rating,
            Some(HvacRating {
                kind: crate::HvacRatingKind::Seer,
                value: 16.0
            })
        );
        assert_eq!(table.curves.map(|set| set.stages.len()), Some(1));
        assert!(!table.autosize);
    }

    /// With no absolute stage ladder, the table reconstructs it from the
    /// capacity ratios and the scalar capacity, bit for bit.
    #[test]
    fn autosize_reconstruction_multiplies_ratios_by_the_scalar_capacity() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(1_000.0));
        params.insert("cooling_capacity_ratio_stage_0".to_string(), json!(0.5));
        params.insert("cooling_capacity_ratio_stage_1".to_string(), json!(1.2));
        params.insert("cooling_eir_stage_0".to_string(), json!(0.25));
        params.insert("cooling_eir_stage_1".to_string(), json!(0.3));

        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("a DX spec has a stage table");
        assert_eq!(table.stage_capacity_ratios, Some(vec![0.5, 1.2]));
        let capacities = table
            .stage_capacities_w
            .expect("the scalar capacity reconstructs the ladder");
        assert_eq!(capacities.len(), 2);
        for (reconstructed, (ratio, rated)) in capacities
            .iter()
            .zip([(0.5_f64, 1_000.0_f64), (1.2, 1_000.0)])
        {
            assert_eq!(
                reconstructed.to_bits(),
                (ratio * rated).to_bits(),
                "the reconstructed capacity is bit-identical to ratio * rated"
            );
        }
    }

    /// A single-speed unit exposes its resolved scalar capacity as a
    /// one-entry absolute ladder. It has no fabricated ratio or stage-EIR
    /// ladder, and the post-autosize entry point retains the same capacity
    /// view while recording the deferral.
    #[test]
    fn single_speed_reports_its_scalar_capacity_as_one_stage() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("eir".to_string(), json!(0.3));
        let spec = spec("Room AC", params);
        let table = HvacStageTable::from_spec(&spec).expect("a DX spec has a stage table");
        assert!(table.stage_capacity_ratios.is_none());
        assert!(table.stage_eirs.is_empty());
        assert_eq!(table.stage_capacities_w, Some(vec![12_000.0]));

        let post_autosize = HvacStageTable::from_spec_with_autosize(&spec, true)
            .expect("a post-autosize DX spec has a stage table");
        assert!(post_autosize.autosize);
        assert_eq!(post_autosize.stage_capacities_w, Some(vec![12_000.0]));
    }

    /// The explicit-autosize entry point overrides the spec's own flag, so a
    /// post-autosize spec can still report the deferral.
    #[test]
    fn from_spec_with_autosize_overrides_the_derived_flag() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(12_000.0));
        params.insert("eir".to_string(), json!(0.3));
        let spec = spec("Air Conditioner", params);
        assert!(!HvacStageTable::from_spec(&spec).expect("table").autosize);
        assert!(
            HvacStageTable::from_spec_with_autosize(&spec, true)
                .expect("table")
                .autosize,
            "the caller-supplied flag wins"
        );
    }

    /// The autosize flag is read only for the DX classes the resolver owns.
    #[test]
    fn declares_autosize_is_scoped_to_dx_classes() {
        let mut params = Map::new();
        params.insert("autosize_cooling".to_string(), json!(true));
        assert!(declares_autosize(&spec("Air Conditioner", params.clone())));
        assert!(
            !declares_autosize(&spec("Gas Furnace", params)),
            "a non-DX class never reports an autosize deferral"
        );
    }

    /// A mini-split whose resolution attached no stage table reports the
    /// shared runtime fallback ladder instead of no ratios, so the inspection
    /// surface and the assembled equipment agree on the stages.
    #[test]
    fn mini_split_without_a_stage_table_reports_the_fallback_ladder() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("speed_control_mode".to_string(), json!("variable_speed"));
        let table = HvacStageTable::from_spec(&spec("MSHP Cooler", params))
            .expect("a mini-split has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(
                hares_equipment::hvac::heat_pump::constants::MSHP_COOLING_DEFAULT_STAGE_RATIOS
                    .to_vec()
            )
        );
        assert_eq!(
            table.stage_capacities_w.as_ref().map(Vec::len),
            Some(4),
            "the fallback ratios reconstruct the absolute ladder"
        );
    }

    /// An `Air Conditioner` declared as a mini-split uses the same shared
    /// fallback ladder as the runtime equipment.
    #[test]
    fn mini_split_air_conditioner_reports_the_fallback_ladder() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("system_type".to_string(), json!("mini-split"));
        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("a DX spec has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(
                hares_equipment::hvac::heat_pump::constants::MSHP_COOLING_DEFAULT_STAGE_RATIOS
                    .to_vec()
            )
        );
    }

    /// A mini-split heater with a declared minimum compressor fraction is
    /// reported with that even family, not the shipped heating table.
    #[test]
    fn mini_split_heater_reports_the_declared_minimum_fraction_family() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("heating_eir".to_string(), json!(0.35));
        params.insert("number_of_speeds".to_string(), json!(4));
        params.insert("min_compressor_fraction".to_string(), json!(0.25));
        let table = HvacStageTable::from_spec(&spec("MSHP Heater", params))
            .expect("a mini-split heater has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(vec![0.25, 0.5, 0.75, 1.0])
        );
    }

    /// A one-capacity mini-split heater expands to the runtime fallback
    /// ladder, including the absolute capacities reconstructed from its rated
    /// scalar, rather than reporting a single-stage table the unit does not run.
    #[test]
    fn mini_split_heater_one_capacity_reports_the_expanded_fallback_ladder() {
        let mut params = Map::new();
        params.insert("heating_capacity_w".to_string(), json!(10_000.0));
        params.insert("heating_capacity_w_stage_0".to_string(), json!(10_000.0));
        params.insert("heating_eir".to_string(), json!(0.35));
        params.insert("number_of_speeds".to_string(), json!(1));
        let table = HvacStageTable::from_spec(&spec("MSHP Heater", params))
            .expect("a mini-split heater has a stage table");
        assert_eq!(
            table.stage_capacity_ratios,
            Some(hares_equipment::hvac::heat_pump::constants::MSHP_DEFAULT_STAGE_RATIOS.to_vec())
        );
        assert_eq!(table.stage_capacities_w.as_ref().map(Vec::len), Some(4));
        assert_eq!(
            table
                .stage_capacities_w
                .expect("the fallback ladder is absolute")
                .last()
                .copied(),
            Some(12_000.0)
        );
    }

    /// A measured absolute stage table is authoritative: the fallback does
    /// not replace it, and no ratio channel is fabricated.
    #[test]
    fn mini_split_measured_stage_table_suppresses_the_fallback() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_capacity_w_stage_0".to_string(), json!(12_000.0));
        params.insert("cooling_capacity_w_stage_1".to_string(), json!(24_000.0));
        let table = HvacStageTable::from_spec(&spec("MSHP Cooler", params))
            .expect("a mini-split has a stage table");
        assert_eq!(table.stage_capacity_ratios, None);
        assert_eq!(table.stage_capacities_w, Some(vec![12_000.0, 24_000.0]));
    }

    /// A non-mini-split without a resolved stage table keeps its scalar stage
    /// and reports no fabricated ratio ladder.
    #[test]
    fn non_mini_split_without_a_stage_table_has_no_fallback_ratios() {
        let mut params = Map::new();
        params.insert("cooling_capacity_w".to_string(), json!(24_000.0));
        params.insert("cooling_eir".to_string(), json!(0.3));
        params.insert("number_of_speeds".to_string(), json!(2));
        let table = HvacStageTable::from_spec(&spec("Air Conditioner", params))
            .expect("a DX spec has a stage table");
        assert_eq!(table.stage_capacity_ratios, None);
        assert_eq!(table.stage_capacities_w, Some(vec![24_000.0]));
    }
}
