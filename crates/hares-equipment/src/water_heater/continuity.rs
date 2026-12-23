//! Storage water heater first-law continuity capture and application.
//!
//! Shared by every storage water heater so the capture formula, range
//! validation, atomic schedule-source restore, and high-limit warning behave
//! identically across fuel and technology types. Tankless and non-water
//! heater equipment have no storage tank and fail closed on `Preserve`.

use hares_types::{HaresError, ScheduleSource, ScheduleSourceState, Warning};

use crate::schedule_helpers::{capture_schedule_source_state, restore_optional_source};
use crate::{EquipmentContinuityState, WaterHeaterContinuityState};

use super::tank::StratifiedTank;

/// Valid range of a captured mean tank temperature [°C]: finite and in
/// `[0.0, 100.0)`. Out-of-range or non-finite values fail closed.
const CONTINUITY_TANK_TEMP_MIN_C: f64 = 0.0;
const CONTINUITY_TANK_TEMP_LIMIT_C: f64 = 100.0;

/// Captures a storage tank's volume-weighted mean temperature and the mutable
/// positions of its draw, mains, and appliance schedule sources.
pub(super) fn capture_storage_continuity(
    tank: &StratifiedTank,
    draw_source: Option<&ScheduleSource>,
    mains_source: Option<&ScheduleSource>,
    appliance_source: Option<&ScheduleSource>,
) -> EquipmentContinuityState {
    EquipmentContinuityState::WaterHeater(WaterHeaterContinuityState {
        mean_tank_temp_c: tank.volume_weighted_mean_temp_c(),
        draw_source_state: draw_source.map(capture_schedule_source_state),
        mains_source_state: mains_source.map(capture_schedule_source_state),
        appliance_draw_source_state: appliance_source.map(capture_schedule_source_state),
    })
}

/// The mutable schedule-source slots a replacement applies continuity state
/// to: draw, mains, and wet-appliance draw cursors.
pub(super) struct StorageScheduleSources<'a> {
    pub(super) draw: &'a mut Option<ScheduleSource>,
    pub(super) mains: &'a mut Option<ScheduleSource>,
    pub(super) appliance: &'a mut Option<ScheduleSource>,
}

/// Applies a water heater continuity state to an initialized replacement.
///
/// All validation runs before any mutation: the mean temperature must be
/// finite and in `[0.0, 100.0)`, and every schedule source restore must be
/// compatible (preflighted on a clone). The replacement's nodes are then set
/// verbatim to the donor's mean; when that mean exceeds the replacement's own
/// high limit, a structured warning is recorded and the nodes stay verbatim so
/// the replacement's high-limit cutout holds heating off naturally.
pub(super) fn apply_storage_continuity(
    equipment_name: &str,
    tank: &mut StratifiedTank,
    max_tank_temp_c: f64,
    state: &EquipmentContinuityState,
    schedule_sources: StorageScheduleSources<'_>,
    warnings: &mut Vec<Warning>,
) -> crate::Result<f64> {
    let EquipmentContinuityState::WaterHeater(state) = state else {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: does not support {} state continuity",
            state.domain_name()
        )));
    };
    let StorageScheduleSources {
        draw: draw_source,
        mains: mains_source,
        appliance: appliance_source,
    } = schedule_sources;
    let mean_tank_temp_c = state.mean_tank_temp_c;
    if !mean_tank_temp_c.is_finite()
        || !(CONTINUITY_TANK_TEMP_MIN_C..CONTINUITY_TANK_TEMP_LIMIT_C).contains(&mean_tank_temp_c)
    {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: continuity mean tank temperature {mean_tank_temp_c} C must be \
             finite and within [0, 100) C"
        )));
    }
    preflight_optional_source(equipment_name, draw_source, &state.draw_source_state)?;
    preflight_optional_source(equipment_name, mains_source, &state.mains_source_state)?;
    preflight_optional_source(
        equipment_name,
        appliance_source,
        &state.appliance_draw_source_state,
    )?;

    restore_preflighted_source(equipment_name, draw_source, &state.draw_source_state)?;
    restore_preflighted_source(equipment_name, mains_source, &state.mains_source_state)?;
    restore_preflighted_source(
        equipment_name,
        appliance_source,
        &state.appliance_draw_source_state,
    )?;
    tank.set_uniform_temperature_c(mean_tank_temp_c)?;

    if mean_tank_temp_c > max_tank_temp_c {
        warnings.push(Warning::new(
            equipment_name.to_string(),
            format!(
                "preserved tank mean temperature {mean_tank_temp_c:.3} C exceeds the \
                 replacement high limit {max_tank_temp_c:.3} C; heating stays cut out until \
                 the tank cools below the limit"
            ),
        ));
    }
    Ok(mean_tank_temp_c)
}

fn preflight_optional_source(
    equipment_name: &str,
    source: &Option<ScheduleSource>,
    saved: &Option<ScheduleSourceState>,
) -> crate::Result<()> {
    // `TimeWindows` restores `Stateless` without inspecting its RNG state. A
    // stateless donor has no cursor to carry into a stateful replacement, so
    // reject instead of silently keeping the replacement's initial RNG position.
    if let (Some(source), Some(ScheduleSourceState::Stateless)) = (source.as_ref(), saved)
        && !matches!(source.capture_state(), ScheduleSourceState::Stateless)
    {
        return Err(HaresError::Equipment(format!(
            "{equipment_name}: continuity schedule state cannot be restored: the donor state is \
             stateless but the replacement's {} source is stateful",
            source.kind_name()
        )));
    }
    let mut probe = source.clone();
    restore_optional_source(&mut probe, saved.clone()).map_err(|err| {
        HaresError::Equipment(format!(
            "{equipment_name}: continuity schedule state cannot be restored: {err}"
        ))
    })
}

fn restore_preflighted_source(
    equipment_name: &str,
    source: &mut Option<ScheduleSource>,
    saved: &Option<ScheduleSourceState>,
) -> crate::Result<()> {
    restore_optional_source(source, saved.clone()).map_err(|err| {
        HaresError::Equipment(format!(
            "{equipment_name}: continuity schedule state cannot be restored: {err}"
        ))
    })
}
