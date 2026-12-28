"""The machine-readable input schema's Python surface: `hares.input_schema()`
returns the schema as a dict, and the sections name every input the engine
reads."""

import json

from conftest import HARES_DEFAULTS


def test_input_schema_sections_are_present():
    import hares

    schema = hares.input_schema()
    for section in (
        "config_fields",
        "dwelling_fields",
        "settings_fields",
        "override_classes",
        "removed_keys",
        "schedule_columns",
        "unused_schedule_columns",
        "defaults_files",
        "hpxml_elements",
        "rejected_hpxml_elements",
    ):
        assert section in schema, f"the schema carries {section}"
    assert schema["config_fields"], "the config fields are listed"
    assert schema["hpxml_elements"], "the HPXML elements are listed"


def test_input_schema_publishes_the_duct_leakage_total_or_to_outside_element():
    """The parser's duct-leakage read is declared in the element table."""
    import hares

    schema = hares.input_schema()
    elements = {element["name"]: element for element in schema["hpxml_elements"]}
    assert "TotalOrToOutside" in elements, (
        "the HPXML element table must publish TotalOrToOutside so the parser's "
        "duct-leakage read is declared"
    )
    assert "DuctLeakageMeasurement" in elements["TotalOrToOutside"]["context"], (
        "TotalOrToOutside must be scoped under its DuctLeakageMeasurement context"
    )


def test_input_schema_publishes_every_attached_to_zone_context():
    """AttachedToZone is declared at each element position the parser reads."""
    import hares

    schema = hares.input_schema()
    elements = {element["name"]: element for element in schema["hpxml_elements"]}
    attached = elements["AttachedToZone"]
    for context in (
        "BuildingDetails/Systems/HVAC/*/AttachedToZone",
        "BuildingDetails/Systems/HVAC/HVACControl/AttachedToZone",
        "BuildingDetails/Appliances/*/AttachedToZone",
        "BuildingDetails/Systems/MechanicalVentilation/VentilationFans/VentilationFan/AttachedToZone",
    ):
        assert context in attached["context"], (
            f"AttachedToZone must declare the parser context {context}"
        )
    description = attached["description"].lower()
    assert "appliance" in description, "the description names appliance loads"
    assert "ventilation fan" in description, "the description names ventilation fans"


def test_input_schema_config_fields_name_the_sim_config():
    import hares

    schema = hares.input_schema()
    names = {field["name"] for field in schema["config_fields"]}
    for key in ("start_time", "duration", "time_res", "reports", "master_seed"):
        assert key in names, f"the config key {key} is in the schema"


def test_input_schema_is_json_round_trip_deterministic():
    import hares

    first = json.dumps(hares.input_schema(), sort_keys=True)
    second = json.dumps(hares.input_schema(), sort_keys=True)
    assert first == second


def _assert_unitless_load_fraction_bounds(
    classes: dict[str, dict], class_name: str, field_name: str
) -> None:
    assert class_name in classes, f"the schema publishes the {class_name} override class"
    field = next(
        (field for field in classes[class_name]["fields"] if field["name"] == field_name),
        None,
    )
    assert field is not None, f"{class_name} publishes {field_name}"
    assert field["value_type"] == "number", f"{class_name} publishes a numeric {field_name}"
    assert field.get("unit") is None, f"{class_name} publishes a unitless {field_name}"
    bounds = field["bounds"]
    assert bounds is not None, f"{class_name} publishes bounds on {field_name}"
    assert bounds["min"] == 0.0, f"{class_name} publishes the lower bound on {field_name}"
    assert bounds["max"] == 1.0, f"{class_name} publishes the upper bound on {field_name}"
    assert bounds.get("min_exclusive", False) is False, f"{class_name} includes zero"
    assert bounds.get("max_exclusive", False) is False, f"{class_name} includes one"


def test_input_schema_publishes_hvac_load_fraction_bounds():
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    for name in (
        "Gas Furnace",
        "Electric Furnace",
        "Gas Boiler",
        "Electric Boiler",
        "Electric Baseboard",
        "Air Conditioner",
        "Room AC",
    ):
        _assert_unitless_load_fraction_bounds(classes, name, "fraction_load_served")

    for name in (
        "Ideal HVAC",
        "ASHP Heater",
        "ASHP Cooler",
        "MSHP Heater",
        "MSHP Cooler",
        "GSHP Heater",
        "GSHP Cooler",
        "WSHP Heater",
        "WSHP Cooler",
    ):
        _assert_unitless_load_fraction_bounds(classes, name, "fraction_heating_load_served")
        _assert_unitless_load_fraction_bounds(classes, name, "fraction_cooling_load_served")


def test_heat_pump_coolers_keep_mode_specific_load_fraction_override():
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    for name in ("ASHP Cooler", "MSHP Cooler", "GSHP Cooler", "WSHP Cooler"):
        fields = {field["name"] for field in classes[name]["fields"]}
        assert "fraction_cooling_load_served" in fields, f"{name} publishes its cooling fraction"
        assert "fraction_load_served" not in fields, f"{name} has no generic fraction alias"


def test_input_schema_publishes_the_water_heater_branch_circuit_as_an_object():
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    fields = {
        field["name"]: field
        for field in classes["Electric Resistance Water Heater"]["fields"]
    }
    assert "branch_circuit" in fields, "the resistance water heater publishes branch_circuit"
    assert fields["branch_circuit"]["value_type"] == "object", (
        "a nested branch circuit must publish as an object so the override merge accepts it"
    )


def test_input_schema_publishes_the_secondary_motor_pf_as_an_object():
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    for name in (
        "Electric Furnace",
        "Electric Boiler",
        "Air Conditioner",
        "Room AC",
        "ASHP Heater",
        "ASHP Cooler",
        "MSHP Heater",
        "MSHP Cooler",
        "GSHP Heater",
        "GSHP Cooler",
        "WSHP Heater",
        "WSHP Cooler",
    ):
        fields = {field["name"]: field for field in classes[name]["fields"]}
        assert "secondary_pf" in fields, f"{name} publishes secondary_pf"
        assert fields["secondary_pf"]["value_type"] == "object", (
            f"{name} must publish secondary_pf as an object so the override merge accepts it"
        )


def test_input_schema_omits_secondary_motor_pf_on_inapplicable_classes():
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    for name in (
        "Gas Furnace",
        "Gas Boiler",
        "Electric Baseboard",
        "Ideal HVAC",
    ):
        fields = {field["name"] for field in classes[name]["fields"]}
        assert "secondary_pf" not in fields, f"{name} has no secondary motor"


def test_input_schema_publishes_the_battery_hybrid_and_control_fields():
    """The Battery override class publishes the hybrid configuration and
    control fields with their accepted shapes (never advisory `number`)."""
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    assert "Battery" in classes, "the schema publishes the Battery override class"
    fields = {field["name"]: field for field in classes["Battery"]["fields"]}
    assert fields["dc_pv"]["value_type"] == "object", (
        "the nested dc_pv block is published as an object, not a scalar"
    )
    assert fields["bms_mode"]["value_type"] == "string_or_object", (
        "bms_mode accepts bare variant strings or typed mode objects, never numbers"
    )
    assert fields["grid_export_rule"]["value_type"] == "string", (
        "grid_export_rule accepts variant strings, never numbers"
    )
    assert fields["inverter_ac_limit_w"]["value_type"] == "number"
    assert fields["dc_dc_efficiency"]["value_type"] == "number"


def test_input_schema_publishes_the_ventilation_bypass_fields():
    """The opt-in economizer bypass's three fields, all required together,
    are published on every ventilation override class the override
    channel targets."""
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    for name in ("Ventilation Fan", "HRV", "ERV"):
        assert name in classes, f"the schema publishes the {name} override class"
        fields = {field["name"]: field for field in classes[name]["fields"]}
        for field_name in (
            "bypass_temp_min_c",
            "bypass_temp_max_c",
            "bypass_indoor_min_temp_c",
        ):
            field = fields.get(field_name)
            assert field is not None, f"{name} publishes {field_name}"
            assert field["value_type"] == "number", f"{field_name} is numeric"


def test_input_schema_defaults_files_equal_files_read():
    import hares
    from hares import ParsedDefaults

    parsed = ParsedDefaults(str(HARES_DEFAULTS))
    expected = parsed.read_files()
    assert expected, "the shipped defaults tree carries files"
    schema = hares.input_schema()
    assert schema["defaults_files"] == expected


def test_input_schema_publishes_the_envelope_soil_capacity_mode():
    """The reserved `envelope` override publishes the soil capacity mode as a
    string defaulting to the physical HPXML capacity."""
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    assert "envelope" in classes, "the schema must publish the reserved envelope override"
    fields = {field["name"]: field for field in classes["envelope"]["fields"]}
    mode = fields.get("soil_capacity_mode")
    assert mode is not None, "the envelope override publishes soil_capacity_mode"
    assert mode["value_type"] == "string"
    assert mode["default"] == "physical_hpxml"
    assert "energyplus_parity" in mode["description"]
    assert "soil_volumetric_heat_capacity_j_m3_k" in fields


def test_input_schema_publishes_the_natural_ventilation_override_class():
    """The reserved `natural_ventilation` override is published with the
    operable-window policy's fields and their types."""
    import hares

    schema = hares.input_schema()
    classes = {class_schema["name"]: class_schema for class_schema in schema["override_classes"]}
    assert "natural_ventilation" in classes, (
        "the schema must publish the reserved natural_ventilation override"
    )
    fields = {field["name"]: field for field in classes["natural_ventilation"]["fields"]}
    assert set(fields) == {
        "mode",
        "open_fraction",
        "schedule",
        "close_on_hvac",
        "t_base_c",
        "min_outdoor_temp_c",
        "max_outdoor_temp_c",
        "max_outdoor_humidity_ratio",
        "max_ach",
    }
    assert fields["mode"]["value_type"] == "string"
    assert fields["schedule"]["value_type"] == "object"
    assert fields["close_on_hvac"]["value_type"] == "boolean"
    for number in (
        "open_fraction",
        "t_base_c",
        "min_outdoor_temp_c",
        "max_outdoor_temp_c",
        "max_outdoor_humidity_ratio",
        "max_ach",
    ):
        assert fields[number]["value_type"] == "number", f"{number} is numeric"
