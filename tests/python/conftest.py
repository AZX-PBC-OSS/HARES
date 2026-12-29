"""Shared pytest fixtures for HARES tests."""

from __future__ import annotations

import ast
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest
import tomli_w
from skip_gate import pytest_addoption, pytest_configure  # noqa: F401  (hooks)

if TYPE_CHECKING:
    from hares import Battery, Dwelling, ParsedDefaults, ParsedHpxml, ReportSpec, SimulationConfig
    from hares._hares_types import ZoneManifestDict

# Every test runs off the network unless marked ``network`` (offline_guard).
pytest_plugins = ["offline_guard_plugin", "pytester"]

ROOT = Path(__file__).resolve().parents[2]
PYTHON_SRC = ROOT / "python"

if str(PYTHON_SRC) not in sys.path:
    sys.path.insert(0, str(PYTHON_SRC))

# The helics wheel's libzmq exports the C++ standard-library symbols it was
# built against without declaring libstdc++ as a dependency, so importing
# helics before pyarrow poisons symbol resolution and the first pyarrow
# parquet writer segfaults. Importing pyarrow first resolves every symbol
# from libstdc++ and both libraries work. Every worker process imports this
# conftest before any test module, which fixes the order for the whole run;
# the defect and its signal are pinned in test_helics_pyarrow_symbol_order.py.
import pyarrow.parquet  # noqa: E402, F401  (must precede any helics import)

HARES_DEFAULTS = ROOT / "python" / "hares" / "defaults"
HPXML = str(ROOT / "tests/fixtures/hpxml/ochre_samples/base.xml")
WEATHER = str(ROOT / "data/examples/USA_CO_Denver.Intl.AP.725650_TMY3.epw")
SCHEDULE = str(ROOT / "data/examples/BEopt_example_schedule.csv")

# The ResStock corpus home whose weather is CSV (no pressure column): the
# pressure tests resolve it to Denver's elevation and pin the ISA pressure
# the evaluator must produce there.
RESSTOCK_FIXTURE = ROOT / "tests/fixtures/resstock/2025.1"
RESSTOCK_HOME = str(RESSTOCK_FIXTURE / "bldg0176227/home.xml")
RESSTOCK_SCHEDULE = str(RESSTOCK_FIXTURE / "bldg0176227/in.schedules.csv")
RESSTOCK_WEATHER = str(RESSTOCK_FIXTURE / "weather/G0600770_2018.csv")
DENVER_ELEVATION_M = 1609.344
# The ISA barometric pressure at DENVER_ELEVATION_M; the Rust evaluator
# tests assert the same value (to 1e-6).
DENVER_ISA_PRESSURE_KPA = 83.42758502320876
# The site dict `resample_weather` takes: the fixture home's own coordinates
# (the HPXML site) with the elevation overridden to Denver's.
RESSTOCK_DENVER_SITE: dict[str, float] = {
    "latitude_deg": 37.89,
    "longitude_deg": -121.24,
    "elevation_m": DENVER_ELEVATION_M,
    "utc_offset_h": -8.0,
}
# The elevations every fail-closed elevation boundary must reject: outside
# [-500, 9000] m or not finite.
INVALID_ELEVATIONS_M = (
    float("nan"),
    float("inf"),
    float("-inf"),
    -500.1,
    9000.1,
)

# The removed-key messages the four site keywords raise on every Python
# constructor, exactly as the Rust removed-keys table spells them. One
# constant: every Python pin of the message reads it, so a wording change
# is one edit, and the pins assert the full text, not a fragment.
REMOVED_SITE_KEYWORD_MESSAGES: dict[str, str] = {
    "latitude": (
        "configuration key 'latitude' was removed: pass site_location = "
        "SiteLocationOverride(latitude_deg=...)"
    ),
    "longitude": (
        "configuration key 'longitude' was removed: pass site_location = "
        "SiteLocationOverride(longitude_deg=...)"
    ),
    "elevation_m": (
        "configuration key 'elevation_m' was removed: pass site_location = "
        "SiteLocationOverride(elevation_m=...)"
    ),
    "utc_offset_h": (
        "configuration key 'utc_offset_h' was removed: pass site_location = "
        "SiteLocationOverride(utc_offset_h=...)"
    ),
}

# The modules marked ochre import OCHRE (or its group's xmltodict) at module
# level, with no skip guard, and marker selection applies only after a module
# is imported. The rule:
# - Found by directory collection, they are left out unless the -m expression
#   can select a test marked ochre, alone or also slow (selects_ochre). The
#   default "not slow and not ochre" leaves them out; "ochre", "not slow" or
#   no expression collects them.
# - Named on the command line, a module is always collected (pytest does not
#   consult pytest_ignore_collect for its own arguments).
# A collected module imports OCHRE, so without the ochre dependency group the
# run fails with a collection error: it never skips.
OCHRE_MODULES = frozenset(
    {
        "test_ochre_parity.py",
        "test_thermal_trace.py",
        "test_ashrae_reference.py",
        "test_ochre_units.py",
    }
)


class _NotPlainMarkerLogic(Exception):
    pass


def _matches(node: ast.expr, marks: frozenset[str]) -> bool:
    match node:
        case ast.Name(id=name):
            return name in marks
        case ast.UnaryOp(op=ast.Not(), operand=operand):
            return not _matches(operand, marks)
        case ast.BoolOp(op=ast.And(), values=values):
            return all(_matches(v, marks) for v in values)
        case ast.BoolOp(op=ast.Or(), values=values):
            return any(_matches(v, marks) for v in values)
        case _:
            raise _NotPlainMarkerLogic


def selects_ochre(markexpr: str) -> bool:
    """Whether a -m expression can select a test marked ochre (alone or also slow).

    Marker names joined by and, or, not and parentheses are evaluated here;
    any other expression (marker keyword arguments, or one pytest itself will
    reject) counts as selecting, so the modules are collected and fail loudly
    rather than being left out.
    """
    if not markexpr.strip():
        return True
    try:
        tree = ast.parse(markexpr, mode="eval")
        return any(
            _matches(tree.body, marks)
            for marks in (frozenset({"ochre"}), frozenset({"ochre", "slow"}))
        )
    except (SyntaxError, _NotPlainMarkerLogic):
        return True


def pytest_ignore_collect(collection_path: Path, config: pytest.Config) -> bool | None:
    markexpr: str = config.getoption("markexpr") or ""
    if collection_path.name in OCHRE_MODULES and not selects_ochre(markexpr):
        return True
    return None


def reports_for(verbosity: int = 0, csv_path: str | None = None) -> list[ReportSpec]:
    """The report requests for a test run: a ``verbosity`` memory report
    (its batches are the frame a finished run's ``RunResult`` reports
    carry, read through ``ReportResult.table()``), plus a csv file
    destination when a test reads the file. Reports live only where a test
    declares them: nothing is recorded that no report requests."""
    from hares import Destination, ReportSpec, Selection

    reports: list[ReportSpec] = []
    if verbosity >= 0:
        reports.append(
            ReportSpec("frame", Selection.verbosity(verbosity), Destination.memory())
        )
    if csv_path is not None:
        reports.append(
            ReportSpec("file", Selection.verbosity(max(verbosity, 0)), Destination.csv(csv_path))
        )
    return reports


MULTIZONE_HPXML = ROOT / "data" / "examples" / "BEopt_example.xml"
MULTI_HEAD_HPXML = ROOT / "tests/fixtures/hpxml/multizone_multi_head_minisplit.xml"


def multi_head_manifest(
    heating_c: float = 20.0, cooling_c: float = 25.0
) -> ZoneManifestDict:
    """A valid two-zone manifest for the multi-head mini-split fixture."""
    return {
        "schema_version": 1,
        "zones": [
            {
                "key": "living",
                "kind": "indoor",
                "conditioning": "conditioned",
                "display_name": "Living",
                "floor_area_m2": 40.0,
                "volume_m3": 100.0,
                "heating_setpoint_c": heating_c,
                "cooling_setpoint_c": cooling_c,
            },
            {
                "key": "bedroom",
                "kind": "indoor",
                "conditioning": "conditioned",
                "display_name": "Bedroom",
                "floor_area_m2": 30.0,
                "volume_m3": 75.0,
                "heating_setpoint_c": heating_c,
                "cooling_setpoint_c": cooling_c,
            },
        ],
        "occupancy": [
            {"zone_key": "living", "share": 0.6},
            {"zone_key": "bedroom", "share": 0.4},
        ],
    }


def multizone_hpxml() -> ParsedHpxml:
    """The BEopt example home with its ventilation fan bound to the
    manifest's conditioned host zone, ready for a multi-zone manifest."""
    from hares import ParsedHpxml

    text = MULTIZONE_HPXML.read_text()
    fan = "<SystemIdentifier id='WholeVentilationFan'/>"
    assert text.count(fan) == 1, "the fixture declares one whole-house ventilation fan"
    patched = text.replace(fan, fan + '<AttachedToZone idref="living"/>')
    return ParsedHpxml.from_text(patched)


def multizone_manifest() -> ZoneManifestDict:
    """A valid two-indoor-zone manifest over the BEopt example home: a
    conditioned living zone, a floating unconditioned sunroom, an explicit
    partition and open doorway, HVAC bindings, and occupancy shares."""
    return {
        "schema_version": 1,
        "zones": [
            {
                "key": "living",
                "kind": "indoor",
                "conditioning": "conditioned",
                "display_name": "Living",
                "floor_area_m2": 74.322432,
                "volume_m3": 181.227817,
                "heating_setpoint_c": 20.0,
                "cooling_setpoint_c": 27.0,
            },
            {
                "key": "sunroom",
                "kind": "indoor",
                "conditioning": "unconditioned",
                "display_name": "Sunroom",
                "floor_area_m2": 37.161216,
                "volume_m3": 90.613909,
            },
        ],
        "partitions": [
            {
                "id": "living-sunroom-partition",
                "zone_a": "living",
                "zone_b": "sunroom",
                "area_m2": 12.0,
                "r_value_m2_k_w": 0.65,
            }
        ],
        "doorways": [
            {
                "connection_id": "living-sunroom-door",
                "zone_a": "living",
                "zone_b": "sunroom",
                "width_m": 0.9,
                "height_m": 2.1,
                "open_fraction": 1.0,
            }
        ],
        "hvac_bindings": [
            {"equipment": "ASHP Heater", "zone_key": "living"},
            {"equipment": "ASHP Cooler", "zone_key": "living"},
        ],
        "occupancy": [
            {"zone_key": "living", "share": 0.7},
            {"zone_key": "sunroom", "share": 0.3},
        ],
    }


def multizone_manifest_toml() -> str:
    """The inline TOML form of :func:`multizone_manifest`."""
    return tomli_w.dumps(multizone_manifest())


def as_float(value: object, what: str = "value") -> float:
    """Narrow a polars ``Series`` reduction to a float.

    A reduction types as a union such as ``PythonLiteral | None`` that
    ``float()`` rejects; a numeric column reduces to ``int``/``float``, so
    assert that before converting. An empty or non-numeric column fails the
    assertion rather than converting to a wrong value."""
    assert isinstance(value, (int, float)), f"{what} must be numeric, got {value!r}"
    return float(value)


def _is_hares_helics_module(name: str) -> bool:
    return name == "hares.helics" or name.startswith("hares.helics.")


def _is_helics_module(name: str) -> bool:
    return (
        name == "helics"
        or name.startswith("helics.")
        or _is_hares_helics_module(name)
    )


def clear_helics_modules() -> None:
    """Drop every cached ``hares.helics`` module so a re-import rebinds ``helics``.

    Prefix-based, so newly added ``hares.helics`` submodules are covered without
    editing this helper. The external ``helics`` wheel module is left untouched.
    """
    for name in [name for name in sys.modules if _is_hares_helics_module(name)]:
        del sys.modules[name]


@pytest.fixture(autouse=True)
def _unresolved_start_method() -> Iterator[None]:
    """Reset any lazily-resolved multiprocessing start method before each test.

    ``VecDwellingGymEnv`` rejects the ``fork`` start method because fork + Rayon
    can deadlock, and on Linux (Python 3.12) any sibling test or library that
    touches ``multiprocessing`` resolves the default (``fork``) into process
    state that the guard cannot distinguish from an explicit user policy.
    Centralizing this reset here protects every test module that constructs a
    ``VecDwellingGymEnv`` regardless of xdist worker scheduling, while tests
    that explicitly monkeypatch ``multiprocessing.get_start_method`` remain
    unaffected.
    """
    import multiprocessing

    multiprocessing.set_start_method(None, force=True)
    yield


@pytest.fixture
def restore_helics_modules() -> Iterator[None]:
    """Put back the real ``helics`` and ``hares.helics`` modules after the test.

    For a test that re-imports ``hares.helics`` under a fake ``helics``:
    without it the fake-bound modules stay in ``sys.modules``, and every later
    test in the process that imports them gets the fake.
    """
    import hares

    saved = {name: module for name, module in sys.modules.items() if _is_helics_module(name)}
    package = hares.__dict__.get("helics")
    yield
    for name in [name for name in sys.modules if _is_helics_module(name)]:
        del sys.modules[name]
    sys.modules.update(saved)
    if package is None:
        hares.__dict__.pop("helics", None)
    else:
        hares.__dict__["helics"] = package


def equipment_telemetry(dw: Dwelling, name: str) -> dict:
    """The named equipment's telemetry after the latest step."""
    return next(eq.telemetry() for eq in dw.equipment() if eq.name == name)


def make_hybrid_battery(
    name: str = "Hybrid",
    *,
    bms_mode: str | dict[str, Any] = "Manual",
    capacity_w: float = 6000.0,
    capacity_j: float = 48600000.0,
    max_charge_w: float = 5000.0,
    max_discharge_w: float = 5000.0,
    inverter_ac_limit_w: float = 5000.0,
    dc_dc_efficiency: float | None = None,
    initial_soc: float | None = None,
    min_soc: float | None = None,
    shading: dict[str, Any] | None = None,
    iam: dict[str, Any] | None = None,
    bifacial: dict[str, Any] | None = None,
    soiling: dict[str, Any] | None = None,
    grid_forming: bool | None = None,
    grid_export_rule: str | None = None,
) -> Battery:
    """A DC-coupled hybrid battery behind a shared AC inverter. The nested
    `dc_pv` block carries the optional optics; the shared AC ceiling and the
    control travel alongside it. The coordinated-pipeline and dynamic-roster
    tests share this construction."""
    from hares import Battery

    dc_pv: dict[str, Any] = {
        "capacity_w": capacity_w,
        "tilt_deg": 20.0,
        "azimuth_deg": 180.0,
    }
    if shading is not None:
        dc_pv["shading"] = shading
    if iam is not None:
        dc_pv["iam"] = iam
    if bifacial is not None:
        dc_pv["bifacial"] = bifacial
    if soiling is not None:
        dc_pv["soiling"] = soiling
    return Battery(
        name,
        capacity_j=capacity_j,
        max_charge_w=max_charge_w,
        max_discharge_w=max_discharge_w,
        dc_pv=dc_pv,
        inverter_ac_limit_w=inverter_ac_limit_w,
        dc_dc_efficiency=dc_dc_efficiency,
        bms_mode=bms_mode,
        initial_soc=initial_soc,
        min_soc=min_soc,
        grid_forming=grid_forming,
        grid_export_rule=grid_export_rule,
    )


def make_dwelling(
    duration_s: int = 300,
    time_res_s: int = 60,
    seed: int = 0,
    verbosity: int = 0,
    start_time: str = "2019-01-01T00:00:00",
    sim_config=None,
    csv_path: str | None = None,
    metrics: bool = True,
    defaults: str | ParsedDefaults | None = None,
    **kw,
):
    """Build and initialize a dwelling from the committed BEopt inputs.

    The sim config states every field the tests' frames read: the
    ``verbosity`` memory report keeps the recorder's batches in memory,
    which the finished run's ``RunResult`` carries and a report's
    ``table()`` reads for the full schema; ``csv_path`` adds a csv file
    destination when a test reads the file. ``metrics`` requests the run
    metrics the tests read (pass ``metrics=False`` for a run that must
    carry none). Nothing in the engine defaults a report on: nothing is
    recorded that no report requests, and no metrics are computed that
    were not requested.
    """
    from hares import Dwelling, SimulationConfig

    if sim_config is None:
        sim_config = SimulationConfig(
            start_time=start_time,
            duration=duration_s,
            time_res=time_res_s,
            master_seed=seed,
            reports=reports_for(verbosity, csv_path),
            metrics=metrics,
        )
    dw = Dwelling.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        config=sim_config,
        defaults=str(HARES_DEFAULTS) if defaults is None else defaults,
        bldg_id=42,
        **kw,
    )
    dw.initialize()
    return dw


def make_resstock_dwelling(
    config: SimulationConfig,
    elevation_m: float = DENVER_ELEVATION_M,
    bldg_id: int = 176227,
) -> Dwelling:
    """The ResStock corpus home over its CSV weather, resolved to the given
    site elevation (the config's site elevation override, Denver's by
    default). Constructed but uninitialized: the caller decides the
    lifecycle it tests. Copies ``config`` before setting the site override
    so the caller's instance is not mutated. The hares imports are inside
    the body like ``make_dwelling``'s."""
    from hares import Dwelling, SimulationConfig, SiteLocationOverride

    copied = SimulationConfig.from_toml(config.to_toml())
    copied.site_location = SiteLocationOverride(
        latitude_deg=copied.site_location.latitude_deg,
        longitude_deg=copied.site_location.longitude_deg,
        elevation_m=elevation_m,
        utc_offset_h=copied.site_location.utc_offset_h,
    )
    return Dwelling.from_hpxml(
        RESSTOCK_HOME,
        RESSTOCK_SCHEDULE,
        RESSTOCK_WEATHER,
        config=copied,
        bldg_id=bldg_id,
    )


class CustomEquipmentFailure(Exception):
    """The failure a test's custom equipment raises. A direct ``Exception``
    subclass, not an engine ``RuntimeError`` or ``ValueError``, so the batch
    tests prove the fallback isolates the whole ``Exception`` family, not
    only the engine's own two. Distinct from ``HaresSimulationError`` so a
    test can tell the original exception the row preserves from a mapped
    engine one."""


def make_raising_custom_equipment_dwelling(
    *,
    duration_s: int = 600,
    time_res_s: int = 60,
    seed: int = 0,
    failure_hook: str = "step",
    exception: CustomEquipmentFailure | None = None,
) -> tuple[Dwelling, dict[str, bool]]:
    """Build and initialize a base.xml dwelling carrying a no-op custom
    equipment whose selected hook raises :class:`CustomEquipmentFailure` while
    the returned ``state["fail"]`` is set. Pass ``exception`` to verify that
    the caller receives that exact object.

    The flag is clear through construction, ``initialize`` and warm-up, so the
    dwelling reaches a stepable state with the equipment contributing nothing;
    a test sets it just before the step it wants to fail. ``state`` is shared
    with the blueprint's factory, so every fresh instance a build creates
    reads the same flag.
    """
    from hares import (
        ControlCapabilities,
        CoreOutput,
        CustomEquipment,
        DwellingBlueprint,
        EndUse,
        EquipmentDescriptor,
        Mode,
        SimulationConfig,
    )

    state: dict[str, bool] = {"fail": False, "fail_validation": False}

    class Raising(CustomEquipment):
        def descriptor(self) -> EquipmentDescriptor:
            return EquipmentDescriptor(
                name="PyRaising",
                end_use=EndUse.OTHER,
                equipment_type="PyRaising",
                control_capabilities=ControlCapabilities.POWER_SETPOINT,
            )

        def validate_control(self, signal) -> None:
            if state["fail_validation"]:
                raise CustomEquipmentFailure("control validation failed", 23)

        def update_control(self, env) -> Mode:
            if state["fail"] and failure_hook == "update_control":
                raise exception or CustomEquipmentFailure("the model failed", 17)
            return Mode.Off

        def apply_control(self, signal) -> None:
            if state["fail"] and failure_hook == "apply_control":
                raise exception or CustomEquipmentFailure("the model failed", 17)

        def step(self, env, dt_s, ports) -> CoreOutput:
            if state["fail"] and failure_hook == "step":
                raise exception or CustomEquipmentFailure("the model failed", 17)
            return CoreOutput()

    blueprint = DwellingBlueprint.from_hpxml(
        HPXML,
        SCHEDULE,
        WEATHER,
        defaults=str(HARES_DEFAULTS),
        bldg_id=42,
        config=SimulationConfig(
            start_time="2019-01-01T00:00:00",
            duration=duration_s,
            time_res=time_res_s,
            master_seed=seed,
            reports=reports_for(0),
        ),
    )
    blueprint.add_custom_equipment(Raising)
    dwelling = blueprint.build()
    dwelling.initialize()
    return dwelling, state
