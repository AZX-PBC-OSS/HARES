"""Test autosizing and error handling for equipment."""

from typing import Any

import pytest
from conftest import HARES_DEFAULTS, HPXML, SCHEDULE, WEATHER

from hares import (
    PV,
    AirConditioner,
    ASHPCooler,
    ASHPHeater,
    Battery,
    ClothesDryer,
    CookingRange,
    DwellingBlueprint,
    ElectricBaseboard,
    ElectricBoiler,
    ElectricFurnace,
    ElectricResistanceWH,
    EndUse,
    FuelType,
    GasBoiler,
    GasFurnace,
    GasWaterHeater,
    GSHPCooler,
    GSHPHeater,
    HeatPumpWH,
    IdealHVAC,
    IndirectTank,
    MSHPCooler,
    MSHPHeater,
    NaturalVentilationConfig,
    RoomAC,
    SimulationConfig,
    TanklessWaterHeater,
)


def _make_blueprint():
    return DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300,
            time_res=60,
            start_time="2019-01-01T00:00:00",
        ),
    )


def test_missing_capacity_raises():
    # autosize=True is the default, so capacity is optional.
    # Explicitly passing autosize=False requires capacity.
    with pytest.raises(ValueError, match="capacity_w is required"):
        GasFurnace("NoCap", autosize=False)

    with pytest.raises(ValueError, match="capacity_w is required"):
        AirConditioner("NoCap", autosize=False)

    with pytest.raises(ValueError, match="capacity_w is required"):
        ASHPHeater("NoCap", autosize=False)

    with pytest.raises(ValueError, match="capacity_w is required"):
        ASHPCooler("NoCap", autosize=False)

    with pytest.raises(ValueError, match="capacity_w is required"):
        ElectricBaseboard("NoCap", autosize=False)


def test_non_finite_spec_parameter_fails_loudly():
    """A NaN/±inf float in a typed equipment object's spec parameters must
    fail loudly at `add_equipment` — never silently become the field's
    default. The spec-parameters channel (the blueprint's typed equipment
    objects) builds a JSON params map with `json!`, which writes
    non-finite floats as `null` (JSON cannot represent them); downstream
    the null merges into the typed config where an `Option<f64>` field
    deserializes `None` and the field's documented default applies with
    no error anywhere — the silent-substitution class the shared
    Python→JSON converter rejects at the free-form channels (overrides,
    tariffs) and `make_spec` rejects at the spec choke point (one guard,
    every `*_spec_from_py` builder). `oversizing_factor` is the
    discriminator: it is unvalidated at construction and flows into the
    `autosize_heating_factor` spec parameter exactly when `autosize=True`.
    """
    # Control: a finite factor crosses cleanly and builds.
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    bp.add_equipment(
        GasFurnace("FiniteFactor", autosize=True, afue=0.95, oversizing_factor=1.2)
    )
    dw = bp.build()
    dw.initialize()

    # The defect face: non-finite values must raise at the boundary, not
    # silently default.
    for bad in (float("nan"), float("inf"), float("-inf")):
        bp = _make_blueprint()
        bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
        with pytest.raises(ValueError, match="non-finite"):
            bp.add_equipment(
                GasFurnace("BadFactor", autosize=True, afue=0.95, oversizing_factor=bad)
            )


def test_explicit_capacity_heating():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    furnace = GasFurnace("AutoFurnace", capacity_w=15000, afue=0.95)
    bp.add_equipment(furnace)
    dw = bp.build()
    dw.initialize()
    assert "AutoFurnace" in dw.equipment_names()

    for _ in range(5):
        result = dw.step()
        assert result is not None
        power = result["net_electric_power_w"]
        assert abs(power) < 1e9


def test_autosize_heating():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    furnace = GasFurnace("AutoFurnace", autosize=True, afue=0.95)
    bp.add_equipment(furnace)
    dw = bp.build()
    dw.initialize()
    assert "AutoFurnace" in dw.equipment_names()

    for _ in range(5):
        result = dw.step()
        assert result is not None
        power = result["net_electric_power_w"]
        assert abs(power) < 1e9


def test_explicit_capacity_ashp_heater():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    ashp = ASHPHeater("AutoASHP", capacity_w=12000, hspf=9.5, backup_capacity_w=5000)
    bp.add_equipment(ashp)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_autosize_ashp_heater():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    ashp = ASHPHeater("AutoASHP", autosize=True, hspf=9.5, backup_capacity_w=5000)
    bp.add_equipment(ashp)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_explicit_capacity_ashp_cooler():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_COOLING])
    ashp = ASHPCooler("AutoASHP", capacity_w=10000, seer=18.0)
    bp.add_equipment(ashp)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_autosize_ashp_cooler():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_COOLING])
    ashp = ASHPCooler("AutoASHP", autosize=True, seer=18.0)
    bp.add_equipment(ashp)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_explicit_capacity_ac():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_COOLING])
    ac = AirConditioner("AutoAC", capacity_w=10000, seer=16.0)
    bp.add_equipment(ac)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_autosize_ac():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_COOLING])
    ac = AirConditioner("AutoAC", autosize=True, seer=16.0)
    bp.add_equipment(ac)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_autosize_water_heater():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
    wh = GasWaterHeater(
        "AutoWH",
        autosize=True,
        zone_id=1,
        uniform_energy_factor=0.65,
        avg_water_draw_l_per_day=200.0,
    )
    bp.add_equipment(wh)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_autosize_hpwh():
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
    hpwh = HeatPumpWH(
        "AutoHPWH", autosize=True, cop=3.5, zone_id=1, avg_water_draw_l_per_day=200.0
    )
    bp.add_equipment(hpwh)
    dw = bp.build()
    dw.initialize()

    for _ in range(5):
        dw.step()


def test_remove_equipment_by_name():
    bp = _make_blueprint()
    names_before = bp.equipment_names()
    assert len(names_before) >= 2
    bp.remove_equipment(names_before[0])
    names_after = bp.equipment_names()
    assert names_before[0] not in names_after
    assert len(names_after) == len(names_before) - 1


def test_remove_nonexistent_equipment_raises():
    bp = _make_blueprint()
    with pytest.raises(ValueError, match="not found"):
        bp.remove_equipment("NoSuchEquipment")


def test_remove_equipment_single_end_use():
    """remove_equipment_by_end_use accepts a single EndUse, not just a list."""
    bp = _make_blueprint()
    count = bp.remove_equipment_by_end_use(EndUse.WATER_HEATING)
    assert count >= 1
    assert all("Water Heater" not in n for n in bp.equipment_names())


def test_double_build_raises():
    """Building the same blueprint twice raises ValueError."""
    bp = _make_blueprint()
    bp.build()
    with pytest.raises(ValueError, match="already been built"):
        bp.build()


def test_add_equipment_rejects_unsupported_type():
    """Passing an arbitrary object to add_equipment raises ValueError."""
    bp = _make_blueprint()
    with pytest.raises(ValueError, match="must be a typed"):
        bp.add_equipment(
            "not an equipment object"  # pyright: ignore[reportArgumentType]  # runtime refusal check
        )
    with pytest.raises(ValueError, match="must be a typed"):
        bp.add_equipment(42)  # pyright: ignore[reportArgumentType]  # runtime refusal check
    with pytest.raises(ValueError, match="must be a typed"):
        bp.add_equipment(object())  # pyright: ignore[reportArgumentType]  # runtime refusal check


def test_duplicate_equipment_name_rejected():
    """Adding two equipment with the same name is rejected."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    bp.add_equipment(GasFurnace("MyFurnace", afue=0.95))
    with pytest.raises((ValueError, RuntimeError), match="duplicate|already"):
        bp.add_equipment(GasFurnace("MyFurnace", afue=0.95))


def test_negative_capacity_raises():
    with pytest.raises(ValueError, match="capacity_w must be positive"):
        GasFurnace("bad", capacity_w=-5000)


def test_afue_out_of_range_raises():
    with pytest.raises(ValueError, match="afue must be between"):
        GasFurnace("bad", capacity_w=10000, afue=2.0)


def test_negative_tank_volume_raises():
    with pytest.raises(ValueError, match="tank_volume_m3 must be positive"):
        GasWaterHeater("bad", tank_volume_m3=-0.1, heating_capacity_w=4500, zone_id=1)


@pytest.mark.parametrize(
    "heater_class",
    [GasWaterHeater, ElectricResistanceWH, HeatPumpWH, TanklessWaterHeater, IndirectTank],
)
def test_water_heater_without_zone_id_raises(heater_class: type) -> None:
    """A water heater must name the zone it stands in: Python has no HPXML
    location to place it by, so omitting zone_id fails at construction."""
    with pytest.raises(TypeError, match="zone_id"):
        heater_class("NoZone")


_ID_WRAPPER_CLASSES: list[tuple[type[Any], dict[str, Any]]] = [
    (GasFurnace, {}),
    (AirConditioner, {}),
    (RoomAC, {}),
    (ASHPHeater, {}),
    (ASHPCooler, {}),
    (MSHPCooler, {}),
    (MSHPHeater, {}),
    (GSHPHeater, {}),
    (GSHPCooler, {}),
    (ElectricBaseboard, {}),
    (IdealHVAC, {"autosize": True}),
    (GasBoiler, {}),
    (ElectricBoiler, {}),
    (ElectricFurnace, {}),
    (CookingRange, {}),
    (ClothesDryer, {}),
]

_INTEGER_ID_KEYWORD_CASES = [
    pytest.param(cls, base, "zone_id", True, id=f"{cls.__name__}:zone_id")
    for cls, base in _ID_WRAPPER_CLASSES
] + [
    pytest.param(cls, base, "electrical_bus_id", True, id=f"{cls.__name__}:electrical_bus_id")
    for cls, base in _ID_WRAPPER_CLASSES
] + [
    pytest.param(cls, {}, "zone_id", False, id=f"{cls.__name__}:zone_id")
    for cls in (GasWaterHeater, ElectricResistanceWH, HeatPumpWH, TanklessWaterHeater, IndirectTank)
] + [
    pytest.param(
        cls,
        {"zone_id": 1},
        "electrical_bus_id",
        True,
        id=f"{cls.__name__}:electrical_bus_id",
    )
    for cls in (GasWaterHeater, ElectricResistanceWH, HeatPumpWH, TanklessWaterHeater)
] + [
    pytest.param(
        IndirectTank,
        {"zone_id": 1},
        "boiler_loop_id",
        True,
        id="IndirectTank:boiler_loop_id",
    ),
]


@pytest.mark.parametrize(
    ("wrapper_class", "base_kwargs", "keyword", "optional"),
    _INTEGER_ID_KEYWORD_CASES,
)
def test_equipment_wrappers_reject_bool_for_integer_id_keywords(
    wrapper_class: type[Any],
    base_kwargs: dict[str, Any],
    keyword: str,
    optional: bool,
) -> None:
    for flag in (True, False):
        with pytest.raises(TypeError, match=f"{keyword} must be an integer, not bool"):
            wrapper_class("Test", **base_kwargs, **{keyword: flag})
    wrapped = wrapper_class("Test", **base_kwargs, **{keyword: 2})
    assert getattr(wrapped, keyword) == 2
    if optional:
        absent = wrapper_class("Test", **base_kwargs, **{keyword: None})
        assert getattr(absent, keyword) is None


def test_battery_and_pv_wrappers_reject_bool_for_integer_id_keywords() -> None:
    for flag in (True, False):
        with pytest.raises(TypeError, match="electrical_bus_id must be an integer, not bool"):
            Battery("Test", capacity_j=1e7, electrical_bus_id=flag)
        with pytest.raises(TypeError, match=r"backed_buses\[0\] must be an integer, not bool"):
            Battery("Test", capacity_j=1e7, backed_buses=[flag])
        with pytest.raises(TypeError, match="electrical_bus_id must be an integer, not bool"):
            Battery.tesla_pw3(electrical_bus_id=flag)
        with pytest.raises(TypeError, match=r"backed_buses\[0\] must be an integer, not bool"):
            Battery.tesla_pw3(backed_buses=[flag])
        with pytest.raises(TypeError, match="electrical_bus_id must be an integer, not bool"):
            PV("Test", capacity_w=4000.0, tilt=20.0, azimuth=180.0, electrical_bus_id=flag)

    battery = Battery("Test", capacity_j=1e7, electrical_bus_id=2, backed_buses=[1, 2])
    assert battery.electrical_bus_id == 2
    assert battery.backed_buses == [1, 2]
    assert (
        Battery("Test", capacity_j=1e7, electrical_bus_id=None, backed_buses=None)
        .electrical_bus_id
        is None
    )
    assert Battery("Test", capacity_j=1e7, backed_buses=None).backed_buses is None
    assert Battery.tesla_pw3(electrical_bus_id=2).electrical_bus_id == 2
    preset = Battery.tesla_pw3(electrical_bus_id=None, backed_buses=None)
    assert preset.electrical_bus_id is None
    assert preset.backed_buses is None
    pv = PV("Test", capacity_w=4000.0, tilt=20.0, azimuth=180.0, electrical_bus_id=2)
    assert pv.electrical_bus_id == 2
    assert (
        PV("Test", capacity_w=4000.0, tilt=20.0, azimuth=180.0, electrical_bus_id=None)
        .electrical_bus_id
        is None
    )


@pytest.mark.parametrize("value", [0, 65_535], ids=["minimum", "maximum"])
def test_integer_id_keywords_accept_u16_boundaries(value: int) -> None:
    heater = GasWaterHeater("Test", zone_id=value)
    battery = Battery(
        "Test",
        capacity_j=1e7,
        electrical_bus_id=value,
        backed_buses=[value],
    )

    assert heater.zone_id == value
    assert battery.electrical_bus_id == value
    assert battery.backed_buses == [value]


@pytest.mark.parametrize("value", [-1, 65_536], ids=["negative", "above-maximum"])
def test_integer_id_keywords_preserve_overflow_errors(value: int) -> None:
    with pytest.raises(OverflowError):
        GasWaterHeater("Test", zone_id=value)
    with pytest.raises(OverflowError):
        Battery("Test", capacity_j=1e7, electrical_bus_id=value)
    with pytest.raises(OverflowError):
        Battery("Test", capacity_j=1e7, backed_buses=[value])


def test_integer_id_extraction_preserves_conversion_failures() -> None:
    class BrokenIndex:
        def __index__(self) -> int:
            raise RuntimeError("index conversion failed")

    class BrokenSequence:
        def __len__(self) -> int:
            return 1

        def __getitem__(self, index: int) -> int:
            raise RuntimeError("sequence read failed")

    bad_index: Any = BrokenIndex()
    bad_sequence: Any = BrokenSequence()

    with pytest.raises(RuntimeError, match="index conversion failed"):
        GasWaterHeater("Test", zone_id=bad_index)
    with pytest.raises(RuntimeError, match="index conversion failed"):
        Battery("Test", capacity_j=1e7, backed_buses=[bad_index])
    with pytest.raises(RuntimeError, match="sequence read failed"):
        Battery("Test", capacity_j=1e7, backed_buses=bad_sequence)


def test_gas_boiler_construction_and_autosize():
    """GasBoiler can be constructed and added to a blueprint with autosize=True."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    gb = GasBoiler("AutoBoiler", autosize=True, afue=0.95)
    bp.add_equipment(gb)
    dw = bp.build()
    dw.initialize()
    assert "AutoBoiler" in dw.equipment_names()
    for _ in range(5):
        dw.step()


def test_gas_boiler_explicit_capacity():
    """GasBoiler with explicit capacity works."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    gb = GasBoiler("MyBoiler", capacity_w=20000, afue=0.92)
    bp.add_equipment(gb)
    dw = bp.build()
    dw.initialize()
    assert "MyBoiler" in dw.equipment_names()
    for _ in range(5):
        dw.step()


COMBUSTION_FUELS = [
    FuelType.Gas,
    FuelType.Propane,
    FuelType.Oil,
    FuelType.Wood,
    FuelType.Coal,
    FuelType.WoodPellet,
]


def test_combustion_furnace_rejects_electric_and_no_fuel():
    """A combustion furnace refuses the electric and no-fuel variants."""
    for bad in (FuelType.Electric, FuelType.NoFuel):
        with pytest.raises(ValueError, match="combustion fuel") as exc_info:
            GasFurnace("BadFuel", capacity_w=10000, fuel_type=bad)
        assert "GasFurnace" in str(exc_info.value)
        assert str(bad) in str(exc_info.value)


def test_combustion_boiler_rejects_electric_and_no_fuel():
    """A combustion boiler refuses the electric and no-fuel variants."""
    for bad in (FuelType.Electric, FuelType.NoFuel):
        with pytest.raises(ValueError, match="combustion fuel") as exc_info:
            GasBoiler("BadFuel", capacity_w=10000, fuel_type=bad)
        assert "GasBoiler" in str(exc_info.value)
        assert str(bad) in str(exc_info.value)


@pytest.mark.parametrize("fuel", COMBUSTION_FUELS)
@pytest.mark.parametrize("autosize", [True, False])
def test_combustion_furnace_fuel_reaches_the_dwelling(fuel, autosize):
    """The fuel a Python GasFurnace declares reaches the assembled
    equipment's descriptor, for both the autosized and explicit-capacity
    construction paths."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    if autosize:
        furnace = GasFurnace("FuelFurnace", autosize=True, afue=0.9, fuel_type=fuel)
    else:
        furnace = GasFurnace(
            "FuelFurnace", autosize=False, capacity_w=15000, afue=0.9, fuel_type=fuel
        )
    bp.add_equipment(furnace)
    dw = bp.build()
    dw.initialize()
    assert furnace.fuel_type == fuel
    descriptors = {d.name: d for d in dw.equipment_descriptors()}
    assert descriptors["FuelFurnace"].fuel_type == fuel
    for _ in range(3):
        dw.step()


@pytest.mark.parametrize("fuel", COMBUSTION_FUELS)
@pytest.mark.parametrize("autosize", [True, False])
def test_combustion_boiler_fuel_reaches_the_dwelling(fuel, autosize):
    """The fuel a Python GasBoiler declares reaches the assembled
    equipment's descriptor, for both the autosized and explicit-capacity
    construction paths."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    if autosize:
        boiler = GasBoiler("FuelBoiler", autosize=True, afue=0.9, fuel_type=fuel)
    else:
        boiler = GasBoiler(
            "FuelBoiler", autosize=False, capacity_w=15000, afue=0.9, fuel_type=fuel
        )
    bp.add_equipment(boiler)
    dw = bp.build()
    dw.initialize()
    assert boiler.fuel_type == fuel
    descriptors = {d.name: d for d in dw.equipment_descriptors()}
    assert descriptors["FuelBoiler"].fuel_type == fuel
    for _ in range(3):
        dw.step()


def test_combustion_heating_defaults_to_natural_gas():
    """Omitting fuel_type or passing None selects natural gas, not no-fuel."""
    furnace = GasFurnace("DefaultFuelFurnace", capacity_w=10000)
    boiler = GasBoiler("DefaultFuelBoiler", capacity_w=10000)
    explicit_default_furnace = GasFurnace(
        "ExplicitDefaultFuelFurnace", capacity_w=10000, fuel_type=None
    )
    explicit_default_boiler = GasBoiler(
        "ExplicitDefaultFuelBoiler", capacity_w=10000, fuel_type=None
    )
    assert furnace.fuel_type == FuelType.Gas
    assert boiler.fuel_type == FuelType.Gas
    assert explicit_default_furnace.fuel_type == FuelType.Gas
    assert explicit_default_boiler.fuel_type == FuelType.Gas


def test_combustion_fuel_type_is_read_only():
    """The declared fuel cannot drift from the assembled equipment config."""
    furnace = GasFurnace("ReadOnlyFuelFurnace", capacity_w=10000)
    boiler = GasBoiler("ReadOnlyFuelBoiler", capacity_w=10000)
    for equipment in (furnace, boiler):
        with pytest.raises(AttributeError):
            setattr(  # noqa: B010  # deliberate write to verify the read-only contract
                equipment, "fuel_type", FuelType.Oil
            )


def test_electric_furnace_replaces_gas_furnace():
    """ElectricFurnace can replace GasFurnace in a blueprint."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    ef = ElectricFurnace("ElecFurnace", capacity_w=15000, eir=1.0)
    bp.add_equipment(ef)
    dw = bp.build()
    dw.initialize()
    assert "ElecFurnace" in dw.equipment_names()
    for _ in range(5):
        dw.step()


def test_electric_furnace_autosize():
    """ElectricFurnace with autosize=True works."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    ef = ElectricFurnace("AutoElecFurnace", autosize=True, eir=1.0)
    bp.add_equipment(ef)
    dw = bp.build()
    dw.initialize()
    assert "AutoElecFurnace" in dw.equipment_names()
    for _ in range(5):
        dw.step()


def test_electric_boiler_autosize():
    """ElectricBoiler with autosize=True works."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.HVAC_HEATING])
    eb = ElectricBoiler("AutoElecBoiler", autosize=True, eir=1.0)
    bp.add_equipment(eb)
    dw = bp.build()
    dw.initialize()
    assert "AutoElecBoiler" in dw.equipment_names()
    for _ in range(5):
        dw.step()


def test_tankless_water_heater_autosize():
    """TanklessWaterHeater with autosize=True works."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
    twh = TanklessWaterHeater(
        "AutoTankless",
        autosize=True,
        zone_id=1,
        uniform_energy_factor=0.85,
        avg_water_draw_l_per_day=200.0,
    )
    bp.add_equipment(twh)
    dw = bp.build()
    dw.initialize()
    assert "AutoTankless" in dw.equipment_names()
    for _ in range(5):
        dw.step()


def test_indirect_tank_autosize():
    """IndirectTank with autosize=True works."""
    bp = _make_blueprint()
    bp.remove_equipment_by_end_use([EndUse.WATER_HEATING])
    it = IndirectTank(
        "AutoIndirect",
        autosize=True,
        zone_id=1,
        hx_ua_w_per_k=150.0,
        avg_water_draw_l_per_day=200.0,
    )
    bp.add_equipment(it)
    dw = bp.build()
    dw.initialize()
    assert "AutoIndirect" in dw.equipment_names()
    for _ in range(5):
        dw.step()


def test_missing_capacity_gas_boiler_raises():
    with pytest.raises(ValueError, match="capacity_w is required"):
        GasBoiler("NoCap", autosize=False)


def test_missing_capacity_electric_boiler_raises():
    with pytest.raises(ValueError, match="capacity_w is required"):
        ElectricBoiler("NoCap", autosize=False)


def test_missing_capacity_electric_furnace_raises():
    with pytest.raises(ValueError, match="capacity_w is required"):
        ElectricFurnace("NoCap", autosize=False)


def test_missing_capacity_tankless_raises():
    with pytest.raises(ValueError, match="heating_capacity_w is required"):
        TanklessWaterHeater("NoCap", autosize=False, zone_id=1)


def test_missing_tank_volume_indirect_tank_raises():
    with pytest.raises(ValueError, match="tank_volume_m3 is required"):
        IndirectTank("NoVol", autosize=False, zone_id=1)


def test_indirect_tank_rejects_electrical_bus_id():
    tank = IndirectTank("PlainTank", zone_id=1)
    assert not hasattr(tank, "electrical_bus_id")
    bad_kwargs: dict[str, object] = {"zone_id": 1, "electrical_bus_id": 1}
    with pytest.raises(TypeError, match="electrical_bus_id"):
        IndirectTank("NoBus", **bad_kwargs)  # pyright: ignore[reportArgumentType]  # runtime refusal check


def test_afue_out_of_range_gas_boiler_raises():
    with pytest.raises(ValueError, match="afue must be between"):
        GasBoiler("bad", capacity_w=20000, afue=2.0)


@pytest.mark.parametrize(
    "factory",
    [ElectricBaseboard, ElectricBoiler, ElectricFurnace],
    ids=["baseboard", "boiler", "furnace"],
)
@pytest.mark.parametrize(
    "bad_eir",
    [0.0, -1.0, float("nan"), float("inf"), float("-inf")],
    ids=["zero", "negative", "nan", "infinite", "neg-infinite"],
)
def test_electric_resistance_rejects_non_positive_or_non_finite_eir(
    factory, bad_eir: float
) -> None:
    with pytest.raises(ValueError, match="eir must be positive and finite"):
        factory("Bad", autosize=False, capacity_w=10_000.0, eir=bad_eir)


def test_electric_resistance_accepts_positive_finite_eir() -> None:
    for factory in (ElectricBaseboard, ElectricBoiler, ElectricFurnace):
        unit = factory("Ok", autosize=False, capacity_w=10_000.0, eir=1.15)
        assert unit.eir == pytest.approx(1.15)


def test_uef_out_of_range_tankless_raises():
    with pytest.raises(ValueError, match="uniform_energy_factor must be between"):
        TanklessWaterHeater(
            "bad", heating_capacity_w=20000, uniform_energy_factor=2.0, zone_id=1
        )


def test_empty_blueprint_builds():
    """Removing all equipment and building should not crash."""
    bp = _make_blueprint()
    for name in list(bp.equipment_names()):
        bp.remove_equipment(name)
    assert len(bp.equipment_names()) == 0
    dw = bp.build()
    dw.initialize()
    for _ in range(3):
        dw.step()


def test_natural_ventilation_keyword_and_override_cannot_both_be_supplied():
    """The `natural_ventilation=` keyword and `overrides['natural_ventilation']`
    are two spellings of one override; supplying both is refused before the
    dwelling builds."""
    with pytest.raises(ValueError, match="natural_ventilation.*twice"):
        DwellingBlueprint.from_hpxml(
            HPXML,
            SCHEDULE,
            WEATHER,
            defaults=str(HARES_DEFAULTS),
            bldg_id=42,
            config=SimulationConfig(
                duration=300, time_res=60, start_time="2019-01-01T00:00:00"
            ),
            overrides={"natural_ventilation": {"mode": "no_vent"}},
            natural_ventilation=NaturalVentilationConfig(mode="no_vent"),
        )


def test_set_natural_ventilation_refuses_mutation_after_build():
    blueprint = _make_blueprint()
    blueprint.build()

    with pytest.raises(ValueError, match="already been built"):
        blueprint.set_natural_ventilation(NaturalVentilationConfig(mode="no_vent"))


def test_set_natural_ventilation_refuses_an_override_already_on_the_blueprint():
    """A blueprint whose overrides already declare the policy refuses a
    second `set_natural_ventilation`, naming the already-set override."""
    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            duration=300, time_res=60, start_time="2019-01-01T00:00:00"
        ),
        overrides={"natural_ventilation": {"mode": "no_vent"}},
    )
    with pytest.raises(ValueError, match="natural_ventilation.*already set"):
        blueprint.set_natural_ventilation(NaturalVentilationConfig(mode="no_vent"))


@pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
@pytest.mark.parametrize(
    "conflict",
    [
        {"hspf": 9.0},
        {"rating": {"kind": "COP", "value": 4.0}},
        {"stage_eirs": [0.3, 0.28]},
    ],
    ids=["hspf", "rating", "stage-eirs"],
)
def test_heat_pump_heater_cop_rejects_conflicting_efficiency(factory, conflict) -> None:
    with pytest.raises(ValueError, match="cop.*conflicts"):
        factory("HP", autosize=True, cop=4.0, **conflict)


@pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
@pytest.mark.parametrize(
    "bad_cop",
    [0.0, -1.0, float("nan"), float("inf"), float("-inf"), True, "4.0"],
    ids=["zero", "negative", "nan", "inf", "neg-inf", "bool", "text"],
)
def test_heat_pump_heater_rejects_invalid_cop(factory, bad_cop: Any) -> None:
    constructor: Any = factory
    with pytest.raises((TypeError, ValueError), match="cop"):
        constructor("HP", autosize=True, cop=bad_cop)


@pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
@pytest.mark.parametrize(
    "field",
    ["hp_lockout_temp_c", "er_lockout_temp_c"],
)
@pytest.mark.parametrize(
    "bad",
    [float("nan"), float("inf"), float("-inf"), True, "cold"],
    ids=["nan", "inf", "neg-inf", "bool", "text"],
)
def test_heat_pump_heater_rejects_invalid_lockout(factory, field: str, bad: Any) -> None:
    constructor: Any = factory
    with pytest.raises((TypeError, ValueError), match=field):
        constructor("HP", autosize=True, **{field: bad})


@pytest.mark.parametrize("factory", [ASHPHeater, MSHPHeater], ids=["ashp", "mshp"])
def test_heat_pump_heater_cop_and_lockout_round_trip(factory) -> None:
    unit = factory(
        "HP",
        autosize=True,
        cop=4.0,
        hp_lockout_temp_c=-5.0,
        er_lockout_temp_c=3.5,
    )
    assert unit.cop == 4.0
    assert unit.hp_lockout_temp_c == -5.0
    assert unit.er_lockout_temp_c == 3.5


@pytest.mark.parametrize(
    "factory",
    [GasWaterHeater, ElectricResistanceWH, HeatPumpWH],
    ids=["gas", "electric", "heat-pump"],
)
@pytest.mark.parametrize(
    "bad_ua",
    [0.0, -1.0, float("nan"), float("inf"), True, "2.5"],
    ids=["zero", "negative", "nan", "inf", "bool", "text"],
)
def test_water_heater_rejects_invalid_ua(factory, bad_ua: Any) -> None:
    constructor: Any = factory
    with pytest.raises((TypeError, ValueError), match="ua_w_per_k"):
        constructor("WH", zone_id=1, ua_w_per_k=bad_ua)


@pytest.mark.parametrize(
    "factory",
    [GasWaterHeater, ElectricResistanceWH, HeatPumpWH],
    ids=["gas", "electric", "heat-pump"],
)
@pytest.mark.parametrize(
    "bad_jacket",
    [-0.1, float("nan"), float("inf"), True, "1.5"],
    ids=["negative", "nan", "inf", "bool", "text"],
)
def test_water_heater_rejects_invalid_jacket(factory, bad_jacket: Any) -> None:
    constructor: Any = factory
    with pytest.raises((TypeError, ValueError), match="jacket_r_value_m2_k_w"):
        constructor("WH", zone_id=1, jacket_r_value_m2_k_w=bad_jacket)


@pytest.mark.parametrize(
    "factory",
    [GasWaterHeater, ElectricResistanceWH, HeatPumpWH],
    ids=["gas", "electric", "heat-pump"],
)
def test_water_heater_ua_and_jacket_round_trip(factory) -> None:
    unit = factory("WH", zone_id=1, ua_w_per_k=2.5, jacket_r_value_m2_k_w=0.0)
    assert unit.ua_w_per_k == 2.5
    assert unit.jacket_r_value_m2_k_w == 0.0


def test_clothes_dryer_rejects_unvented_combustion_fuel() -> None:
    with pytest.raises(ValueError, match="vented"):
        ClothesDryer("Dryer", fuel_type=FuelType.Gas, vented=False)
    heat_pump = ClothesDryer(
        "Dryer",
        fuel_type=FuelType.Electric,
        vented=False,
        combined_energy_factor=5.2,
    )
    assert heat_pump.vented is False
    assert heat_pump.combined_energy_factor == 5.2


@pytest.mark.parametrize(
    "factory",
    [GSHPHeater, GSHPCooler],
    ids=["gshp-heater", "gshp-cooler"],
)
@pytest.mark.parametrize(
    "bad",
    [0.0, -1.0, float("nan"), float("inf"), True, "large"],
    ids=["zero", "negative", "nan", "inf", "bool", "text"],
)
def test_gshp_rejects_invalid_borehole_fields(factory, bad: Any) -> None:
    constructor: Any = factory
    with pytest.raises((TypeError, ValueError), match="borehole_depth_m"):
        constructor("GSHP", autosize=True, borehole_depth_m=bad)


@pytest.mark.parametrize(
    "factory, extra",
    [
        (GSHPHeater, {"cop": 3.6}),
        (GSHPCooler, {"eer": 20.0}),
    ],
    ids=["gshp-heater", "gshp-cooler"],
)
def test_gshp_requires_capacity_without_autosize(factory, extra) -> None:
    with pytest.raises(ValueError, match="capacity_w is required"):
        factory("GSHP", autosize=False, **extra)


def test_gshp_declared_fields_round_trip() -> None:
    heater = GSHPHeater(
        "GH",
        autosize=True,
        cop=3.6,
        borehole_depth_m=60.0,
        number_of_boreholes=2,
        pump_flow_rate_m3_per_s=0.0002,
    )
    cooler = GSHPCooler(
        "GC",
        autosize=True,
        eer=20.0,
        borehole_depth_m=75.0,
        number_of_boreholes=3,
    )
    assert heater.cop == 3.6
    assert heater.borehole_depth_m == 60.0
    assert heater.number_of_boreholes == 2
    assert heater.pump_flow_rate_m3_per_s == 0.0002
    assert cooler.eer == 20.0
    assert cooler.borehole_depth_m == 75.0
    assert cooler.number_of_boreholes == 3


def test_cooking_range_declared_fields_round_trip() -> None:
    cooking_range = CookingRange(
        "Range",
        fuel_type=FuelType.Electric,
        is_induction=True,
        annual_electric_j=500.0 * 3.6e6,
        zone_id=1,
        usage_multiplier=1.25,
    )
    assert cooking_range.fuel_type == FuelType.Electric
    assert cooking_range.is_induction is True
    assert cooking_range.annual_electric_j == 500.0 * 3.6e6
    assert cooking_range.zone_id == 1
    assert cooking_range.usage_multiplier == 1.25
