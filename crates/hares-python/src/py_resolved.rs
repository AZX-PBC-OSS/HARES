//! The resolved-model read-back serialization shared by
//! `Dwelling.resolved_model()` and `DwellingBlueprint.validate()`.

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

/// The shielding class's provenance label, in the form the read-back
/// records (the class's own spelling).
fn shielding_label(shielding: hares_physics::infiltration::ShieldingClass) -> String {
    match shielding {
        hares_physics::infiltration::ShieldingClass::Normal => "normal".to_string(),
        hares_physics::infiltration::ShieldingClass::Exposed => "exposed".to_string(),
        hares_physics::infiltration::ShieldingClass::WellShielded => "well-shielded".to_string(),
    }
}

/// The terrain class's provenance label the natural-ventilation read-back
/// records.
fn terrain_label(terrain: hares_physics::infiltration::TerrainClass) -> &'static str {
    match terrain {
        hares_physics::infiltration::TerrainClass::Rural => "rural",
        hares_physics::infiltration::TerrainClass::Suburban => "suburban",
        hares_physics::infiltration::TerrainClass::Urban => "urban",
    }
}

/// The boundary kind's spelling in the read-back dict: the parser's
/// `BoundaryType` variant names, the `Other` kind carrying its own text.
fn boundary_kind_label(kind: &hares_input::hpxml::BoundaryType) -> String {
    match kind {
        hares_input::hpxml::BoundaryType::Wall => "Wall".to_string(),
        hares_input::hpxml::BoundaryType::Roof => "Roof".to_string(),
        hares_input::hpxml::BoundaryType::Floor => "Floor".to_string(),
        hares_input::hpxml::BoundaryType::Window => "Window".to_string(),
        hares_input::hpxml::BoundaryType::Skylight => "Skylight".to_string(),
        hares_input::hpxml::BoundaryType::Door => "Door".to_string(),
        hares_input::hpxml::BoundaryType::FoundationWall => "FoundationWall".to_string(),
        hares_input::hpxml::BoundaryType::RimJoist => "RimJoist".to_string(),
        hares_input::hpxml::BoundaryType::Slab => "Slab".to_string(),
        hares_input::hpxml::BoundaryType::Other(text) => text.clone(),
    }
}

/// The assembly warnings as the Python read-back reports them: one
/// `"{source}: {message}"` string per warning, the shape
/// `Dwelling.take_warnings()` returns.
fn warnings_to_py<'py>(
    py: Python<'py>,
    warnings: &[hares_types::Warning],
) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for warning in warnings {
        list.append(warning.to_string())?;
    }
    Ok(list)
}

/// One LUT filter column's snake_case spelling, the Python `Literal` set.
fn filter_column_label(column: hares_input::LutFilterColumn) -> &'static str {
    match column {
        hares_input::LutFilterColumn::ConstructionType => "construction_type",
        hares_input::LutFilterColumn::FinishType => "finish_type",
        hares_input::LutFilterColumn::InsulationDetails => "insulation_details",
    }
}

/// One LUT row selection's snake_case spelling, the Python `Literal` set.
/// `RowSelection` is `#[non_exhaustive]` upstream: a variant this read-back
/// does not yet spell fails loudly rather than emitting a label outside the
/// documented set.
fn row_selection_label(selection: &hares_input::RowSelection) -> PyResult<&'static str> {
    Ok(match selection {
        hares_input::RowSelection::ExactSingleRow => "exact_single_row",
        hares_input::RowSelection::OverlayLastRow { .. } => "overlay_last_row",
        hares_input::RowSelection::NearestR { .. } => "nearest_r",
        hares_input::RowSelection::AmbiguousLastRow { .. } => "ambiguous_last_row",
        hares_input::RowSelection::AmbiguousRTie { .. } => "ambiguous_r_tie",
        hares_input::RowSelection::HighRMinimalFallback { .. } => "high_r_minimal_fallback",
        other => {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unhandled envelope LUT row selection: {other:?}"
            )));
        }
    })
}

/// One boundary's envelope LUT provenance as the Python read-back dict, or
/// `None` when the boundary selected no LUT row (fenestration, slab,
/// explicit material layers, an absent LUT, or a relaxed unknown/unresolved
/// boundary-name fallback; relaxed filter misses, ambiguity, and high-R
/// minimal fallbacks still select a row and carry populated provenance):
/// the winning row's identity, how it was selected, and what each supplied
/// filter did. Shared by `Dwelling.resolved_model()` and
/// `DwellingBlueprint.validate()` so both surfaces expose the one shape.
fn lut_provenance_to_py(
    py: Python<'_>,
    lut: Option<&hares_core::resolved::EnvelopeLutProvenance>,
) -> PyResult<Py<PyAny>> {
    let Some(lut) = lut else {
        return Ok(py.None());
    };
    let row = PyDict::new(py);
    row.set_item("csv_line", lut.row.csv_line)?;
    row.set_item("boundary_name", &lut.row.boundary_name)?;
    row.set_item("boundary_type", &lut.row.boundary_type)?;
    row.set_item("assembly_r_value_m2_k_w", lut.row.assembly_r_value_m2_k_w)?;

    let filter_outcomes = PyList::empty(py);
    for outcome in &lut.filter_outcomes {
        let (column, status, value) = match outcome {
            hares_input::FilterOutcome::Matched { column, value, .. } => {
                (*column, "matched", value.as_str())
            }
            hares_input::FilterOutcome::ColumnUnused { column, provided } => {
                (*column, "column_unused", provided.as_str())
            }
            hares_input::FilterOutcome::NoMatch {
                column, requested, ..
            } => (*column, "no_match", requested.as_str()),
        };
        let entry = PyDict::new(py);
        entry.set_item("column", filter_column_label(column))?;
        entry.set_item("status", status)?;
        entry.set_item("value", value)?;
        filter_outcomes.append(entry)?;
    }

    let dict = PyDict::new(py);
    dict.set_item("row", row)?;
    dict.set_item("selection", row_selection_label(&lut.selection)?)?;
    dict.set_item("filter_outcomes", filter_outcomes)?;
    Ok(dict.into_any().unbind())
}

/// The resolved zone read-back as the `"zones"` list both
/// `Dwelling.resolved_model()` and `DwellingBlueprint.validate()` carry: one
/// dict per zone, ascending zone id, with the canonical name and zone-type
/// label, the conditioned flag, the assembled volume and the resolved floor
/// area.
fn resolved_zones_to_py<'py>(
    py: Python<'py>,
    zones: &[hares_core::resolved::ResolvedZone],
) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for zone in zones {
        let entry = PyDict::new(py);
        entry.set_item("id", zone.id.0)?;
        entry.set_item("name", &zone.name)?;
        entry.set_item("zone_type", zone.zone_type.label())?;
        entry.set_item("is_conditioned", zone.is_conditioned)?;
        entry.set_item("volume_m3", zone.volume_m3)?;
        entry.set_item("floor_area_m2", zone.floor_area_m2)?;
        list.append(entry)?;
    }
    Ok(list)
}

/// One resolved DER grid-code read-back as the Python dict a
/// `ResolvedEquipment` entry carries under `"der_1547"`.
fn resolved_der_1547_to_py<'py>(
    py: Python<'py>,
    der: &hares_core::resolved::ResolvedDer1547,
) -> PyResult<Bound<'py, PyDict>> {
    let block = PyDict::new(py);
    block.set_item("grid_code", der.grid_code.as_str())?;
    block.set_item(
        "technology",
        match der.technology {
            hares_equipment::Der1547Technology::NonSynchronous => "non_synchronous",
            hares_equipment::Der1547Technology::EnergyStorage => "energy_storage",
        },
    )?;
    block.set_item(
        "inverter_priority",
        match der.inverter_priority {
            hares_types::InverterPriority::Watt => "Watt",
            hares_types::InverterPriority::Var => "Var",
            hares_types::InverterPriority::Cpf => "Cpf",
        },
    )?;
    match der.volt_var {
        Some(curve) => {
            let volt_var = PyDict::new(py);
            volt_var.set_item("v1_pu", curve.v1_pu)?;
            volt_var.set_item("v2_pu", curve.v2_pu)?;
            volt_var.set_item("v3_pu", curve.v3_pu)?;
            volt_var.set_item("v4_pu", curve.v4_pu)?;
            volt_var.set_item("q1_pu", curve.q1_pu)?;
            volt_var.set_item("q2_pu", curve.q2_pu)?;
            volt_var.set_item("q3_pu", curve.q3_pu)?;
            volt_var.set_item("q4_pu", curve.q4_pu)?;
            volt_var.set_item("open_loop_response_time_s", curve.open_loop_response_time_s)?;
            volt_var.set_item("q_at_night", curve.q_at_night)?;
            block.set_item("volt_var", volt_var)?;
        }
        None => block.set_item("volt_var", py.None())?,
    }
    match der.volt_watt {
        Some(curve) => {
            let volt_watt = PyDict::new(py);
            volt_watt.set_item("v1_pu", curve.v1_pu)?;
            volt_watt.set_item("v2_pu", curve.v2_pu)?;
            volt_watt.set_item("p1_pu", curve.p1_pu)?;
            volt_watt.set_item("p2_pu", curve.p2_pu)?;
            volt_watt.set_item("open_loop_response_time_s", curve.open_loop_response_time_s)?;
            block.set_item("volt_watt", volt_watt)?;
        }
        None => block.set_item("volt_watt", py.None())?,
    }
    Ok(block)
}

/// The effective physics read-back as the nested `"physics"` dict both
/// `Dwelling.resolved_model()` and `DwellingBlueprint.validate()` carry: the
/// built solver's effective profile and interior-exchange models, one string
/// token each.
fn resolved_physics_to_py<'py>(
    py: Python<'py>,
    physics: &hares_core::resolved::ResolvedPhysics,
) -> PyResult<Bound<'py, PyDict>> {
    let block = PyDict::new(py);
    block.set_item("profile", physics.profile.as_str())?;
    block.set_item("interior_longwave", physics.interior_longwave.as_str())?;
    block.set_item("interior_convection", physics.interior_convection.as_str())?;
    block.set_item(
        "window_interior_convection",
        physics.window_interior_convection.as_str(),
    )?;
    Ok(block)
}

/// The resolved-model read-back as the dict both `Dwelling.resolved_model()`
/// and `DwellingBlueprint.validate()` return: the site with its per-field
/// sources, the clock, every zone's canonical identity and classification,
/// the live `electrical_service` (the uniform seven-key
/// `ResolvedElectricalServiceDict`), every boundary's RC parameters, layers,
/// provenance and LUT selection, the windows and their overhangs, the
/// infiltration block, each configured doorway's resolved design-day sizing
/// open fraction, the resolved natural-ventilation openings, each
/// equipment's typed parameters, active setpoint labels and live metadata
/// (`inverter_capacity_va`, `der_1547` and `hvac_controller`), the active
/// setpoint sources, the built solver's effective `physics` identity and
/// models, and the assembly's construction-time warnings.
pub(crate) fn resolved_model_to_py(
    py: Python<'_>,
    model: &hares_core::ResolvedModel,
) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);

    let site = PyDict::new(py);
    for (value, name, source) in [
        (
            model.site.latitude_deg,
            "latitude_deg",
            model.site.latitude_source,
        ),
        (
            model.site.longitude_deg,
            "longitude_deg",
            model.site.longitude_source,
        ),
        (
            model.site.elevation_m,
            "elevation_m",
            model.site.elevation_source,
        ),
        (
            model.site.utc_offset_h,
            "utc_offset_h",
            model.site.utc_offset_source,
        ),
    ] {
        site.set_item(name, value)?;
        site.set_item(format!("{name}_source"), source.label())?;
    }
    dict.set_item("site", site)?;

    // The run's clock: the first step's local wall clock, the site offset,
    // the step and the simulated step count of the configured horizon - the
    // number a caller checks a report's row count against.
    let clock = PyDict::new(py);
    clock.set_item(
        "start",
        model.clock.start.format("%Y-%m-%dT%H:%M:%S").to_string(),
    )?;
    clock.set_item("utc_offset_s", model.clock.utc_offset_s)?;
    clock.set_item("time_res_s", model.clock.time_res_s)?;
    clock.set_item("steps", model.clock.steps)?;
    dict.set_item("clock", clock)?;

    dict.set_item("zones", resolved_zones_to_py(py, &model.zones)?)?;
    dict.set_item("physics", resolved_physics_to_py(py, &model.physics)?)?;
    dict.set_item(
        "electrical_service",
        crate::utils::resolved_electrical_service_to_py(py, &model.electrical_service)?,
    )?;

    let boundaries = PyList::empty(py);
    for boundary in &model.boundaries {
        let entry = PyDict::new(py);
        entry.set_item("id", &boundary.id)?;
        entry.set_item("kind", boundary_kind_label(&boundary.kind))?;
        entry.set_item("area_m2", boundary.area_m2)?;
        entry.set_item("r_effective_m2k_w", boundary.r_effective_m2k_w)?;
        entry.set_item("films_m2k_w", boundary.films_m2k_w)?;
        entry.set_item("c_j_k", boundary.c_j_k)?;
        entry.set_item("same_zone", boundary.same_zone)?;
        entry.set_item("r_source", boundary.r_source.label())?;
        let layers = PyList::empty(py);
        for layer in &boundary.layers {
            let item = PyDict::new(py);
            item.set_item("r_m2k_w", layer.r_m2k_w)?;
            item.set_item("c_j_m2k", layer.c_j_m2k)?;
            layers.append(item)?;
        }
        entry.set_item("layers", layers)?;
        entry.set_item("lut", lut_provenance_to_py(py, boundary.lut.as_ref())?)?;
        boundaries.append(entry)?;
    }
    dict.set_item("boundaries", boundaries)?;

    let windows = PyList::empty(py);
    for window in &model.windows {
        let entry = PyDict::new(py);
        entry.set_item("id", &window.id)?;
        entry.set_item("area_m2", window.area_m2)?;
        entry.set_item("u_w_m2k", window.u_w_m2k)?;
        entry.set_item("shgc", window.shgc)?;
        entry.set_item(
            "overhang",
            match window.overhang {
                Some(overhang) => {
                    let block = PyDict::new(py);
                    block.set_item("depth_m", overhang.depth_m)?;
                    block.set_item("top_offset_m", overhang.top_offset_m)?;
                    block.set_item("height_m", overhang.height_m)?;
                    block.set_item("sky_dome_factor", overhang.sky_dome_factor)?;
                    block.into_any()
                }
                None => py.None().into_bound(py),
            },
        )?;
        windows.append(entry)?;
    }
    dict.set_item("windows", windows)?;

    let infiltration = PyDict::new(py);
    infiltration.set_item("ach50", model.infiltration.ach50)?;
    infiltration.set_item("ela_m2", model.infiltration.ela_m2)?;
    infiltration.set_item("constant_ach", model.infiltration.constant_ach)?;
    infiltration.set_item("height_m", model.infiltration.height_m)?;
    infiltration.set_item("has_flue", model.infiltration.has_flue)?;
    infiltration.set_item(
        "shielding",
        model.infiltration.shielding.map(shielding_label),
    )?;
    dict.set_item("infiltration", infiltration)?;

    let doorways = PyList::empty(py);
    for doorway in &model.doorways {
        let entry = PyDict::new(py);
        entry.set_item("connection_id", &doorway.connection_id)?;
        entry.set_item("zone_a", doorway.zone_a.0)?;
        entry.set_item("zone_b", doorway.zone_b.0)?;
        entry.set_item("sizing_open_fraction", doorway.sizing_open_fraction)?;
        doorways.append(entry)?;
    }
    dict.set_item("doorways", doorways)?;

    // The resolved AFN natural-ventilation read-back: the scalar configuration
    // the physics received and, per aperture, its geometry and provenance.
    // `None` only with no operable windows and no explicit `no_vent` override.
    match &model.natural_ventilation {
        Some(natural_ventilation) => {
            let block = PyDict::new(py);
            block.set_item("mode", natural_ventilation.mode.label())?;
            block.set_item("terrain", terrain_label(natural_ventilation.terrain))?;
            block.set_item("open_fraction", natural_ventilation.open_fraction)?;
            block.set_item("close_on_hvac", natural_ventilation.close_on_hvac)?;
            block.set_item("t_base_c", natural_ventilation.t_base_c)?;
            block.set_item("min_outdoor_temp_c", natural_ventilation.min_outdoor_temp_c)?;
            block.set_item("max_outdoor_temp_c", natural_ventilation.max_outdoor_temp_c)?;
            block.set_item(
                "max_outdoor_humidity_ratio",
                natural_ventilation.max_outdoor_humidity_ratio,
            )?;
            block.set_item("max_ach", natural_ventilation.max_ach)?;
            block.set_item("schedule_kind", natural_ventilation.schedule_kind)?;
            let openings = PyList::empty(py);
            for opening in &natural_ventilation.openings {
                let entry = PyDict::new(py);
                entry.set_item("azimuth_deg", opening.azimuth_deg)?;
                entry.set_item("openable_area_m2", opening.openable_area_m2)?;
                entry.set_item("height_m", opening.height_m)?;
                entry.set_item("height_source", opening.height_source.label())?;
                entry.set_item("z_bot_m", opening.z_bot_m)?;
                entry.set_item("side_ratio", opening.side_ratio)?;
                entry.set_item("side_ratio_source", opening.side_ratio_source.label())?;
                entry.set_item("discharge_coefficient", opening.discharge_coefficient)?;
                openings.append(entry)?;
            }
            block.set_item("openings", openings)?;
            dict.set_item("natural_ventilation", block)?;
        }
        None => dict.set_item("natural_ventilation", py.None())?,
    }

    // The active setpoint source per side, copied from the equipment specs
    // the schedule resolution stamped (`SetpointSource`, the inputs ledger's
    // setpoint-source rule): every HVAC spec on a side agrees, so the first
    // non-None is the side's source, `None` when no side source resolved.
    let side_source = |side: fn(
        &hares_core::resolved::ResolvedEquipment,
    ) -> &Option<hares_input::SetpointSource>|
     -> Option<hares_input::SetpointSource> {
        model.equipment.iter().find_map(|e| side(e).clone())
    };
    let setpoints = PyDict::new(py);
    for (side, source) in [
        ("heating", side_source(|e| &e.heating_setpoint)),
        ("cooling", side_source(|e| &e.cooling_setpoint)),
    ] {
        match source {
            Some(source) => {
                let json = serde_json::to_value(&source)
                    .map_err(|err| pyo3::exceptions::PyValueError::new_err(err.to_string()))?;
                setpoints.set_item(side, crate::py_tariff::json_value_to_py(py, &json)?)?;
            }
            None => setpoints.set_item(side, py.None())?,
        }
    }
    dict.set_item("setpoints", setpoints)?;

    let equipment = PyList::empty(py);
    for eq in &model.equipment {
        let entry = PyDict::new(py);
        entry.set_item("name", &eq.name)?;
        entry.set_item("id", eq.id.0)?;
        entry.set_item("end_use", eq.end_use.as_str())?;
        let parameters = PyList::empty(py);
        for parameter in &eq.parameters {
            let item = PyDict::new(py);
            item.set_item("name", parameter.name)?;
            item.set_item("value", parameter.value)?;
            item.set_item("unit", parameter.unit.symbol())?;
            parameters.append(item)?;
        }
        entry.set_item("parameters", parameters)?;
        entry.set_item(
            "heating_setpoint",
            eq.heating_setpoint
                .as_ref()
                .map(hares_input::SetpointSource::label),
        )?;
        entry.set_item(
            "cooling_setpoint",
            eq.cooling_setpoint
                .as_ref()
                .map(hares_input::SetpointSource::label),
        )?;
        entry.set_item("inverter_capacity_va", eq.inverter_capacity_va)?;
        match eq.der_1547.as_ref() {
            Some(der) => entry.set_item("der_1547", resolved_der_1547_to_py(py, der)?)?,
            None => entry.set_item("der_1547", py.None())?,
        }
        match eq.hvac_controller.as_ref() {
            Some(controller) => entry.set_item(
                "hvac_controller",
                crate::utils::resolved_hvac_controller_to_py(py, controller)?,
            )?,
            None => entry.set_item("hvac_controller", py.None())?,
        }
        equipment.append(entry)?;
    }
    dict.set_item("equipment", equipment)?;

    dict.set_item("warnings", warnings_to_py(py, &model.warnings)?)?;

    Ok(dict.into_any().unbind())
}
