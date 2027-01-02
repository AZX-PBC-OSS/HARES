# Python Bindings

HARES exposes its Rust simulation engine to Python through [PyO3](https://pyo3.rs/)
and [Maturin](https://www.maturin.rs/). The resulting package is called `hares`.

## Prerequisites

| Tool  | Minimum version | Install |
|-------|----------------|---------|
| Rust  | 1.99+          | [rustup.rs](https://rustup.rs/) |
| uv    | 0.11+          | `brew install uv` or [docs.astral.sh/uv](https://docs.astral.sh/uv/) |
| Python| 3.12-3.13     | Managed by uv (see below) |

## Quick start

```bash
# Clone and initialise submodules
git clone https://github.com/AZX-PBC-OSS/HARES.git
cd HARES
git submodule update --init --recursive

# Create a virtual environment with Python 3.12 and install dev dependencies
uv venv --python 3.12
uv sync

# Build the Rust extension in-place (debug mode, fast iteration)
uv run maturin develop

# Verify the install
uv run python -c "from hares import Dwelling; print('ok')"
```

## Building

### Development (debug, editable)

```bash
uv run maturin develop
```

This compiles the `hares-python` crate as a shared library and installs it
into the active virtualenv as an editable package. Subsequent calls only
recompile changed Rust code.

### Development (release, optimised)

```bash
uv run maturin develop --release
```

Use this when you need representative runtime performance (benchmarks,
profiling, parity tests against OCHRE).

### Wheel (distributable)

```bash
uv run maturin build --release
```

The wheel lands in `target/wheels/` and can be installed with `uv pip install`.
It declares `license = "BSD-3-Clause"` under PEP 639 and ships `LICENSE`,
`THIRD_PARTY_NOTICES.md`, and `THIRD_PARTY_RUST_NOTICES.txt` under
`dist-info/licenses/`.

## How it works

```
pyproject.toml          Maturin build config + Python project metadata
├── crates/hares-python  PyO3 cdylib crate (Cargo.toml lib type = ["cdylib"])
│   └── src/lib.rs       #[pymodule] entry point → hares._hares
└── python/hares/   Pure-Python package that re-exports Rust types
    ├── __init__.py      Dwelling, Fleet, ControlSignal
    ├── _hares.pyi       Type stubs for IDE/mypy support
    ├── adapters/        PyBaMM, PySAM adapters
    ├── data/            ResStock + weather fetching
    ├── rl/              Gymnasium environment wrappers
    └── helics/          HELICS co-simulation
```

Maturin reads `[tool.maturin]` in `pyproject.toml` to find the Rust manifest
(`crates/hares-python/Cargo.toml`) and the Python source root (`python/`).
It compiles the cdylib, names it `hares._hares`, and places the `.so`
alongside the Python source.

## Running tests

```bash
# Rust tests
cargo test

# Python tests (fast, parallel, ~5s)
uv run pytest

# Include slow tests (ResStock fetches, PyBaMM model gen)
uv run pytest -m ""

# Slow tests only
uv run pytest -m slow

# Sequential with output (debugging)
uv run pytest -n0 -s
```

## Optional dependencies

Install extras for specific integrations:

```bash
uv pip install -e ".[sam]"       # NREL PySAM (PV + battery parameter extraction)
uv pip install -e ".[pybamm]"   # PyBaMM electrochemical battery model
uv pip install -e ".[resstock]" # ResStock dataset fetching (boto3, httpx)
uv pip install -e ".[helics]"   # HELICS co-simulation
uv pip install -e ".[rl]"       # Gymnasium RL environments
```

## Usage example

```python
from hares import Destination, Dwelling, ReportSpec, Selection, SimulationConfig, ControlSignal

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    config=SimulationConfig(
        reports=[ReportSpec("frame", Selection.verbosity(2), Destination.memory())],
    ),
    # No `defaults` keyword: the packaged defaults tree the installed
    # package carries (hares.defaults_dir()). An explicit path overrides it.
)
dw.initialize()

# Run a full-year simulation: the return value is the run's RunResult
result = dw.simulate()
print(result.reports[0].table().head())

# Or step through manually with control, then finalise the run
for ts in dw.timesteps():
    signal = ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=24.0)
    dw.apply_control("HVAC Heating", signal)
    obs = dw.step()
result = dw.finish()
```

`defaults` names the directory holding the default schedule profiles
(`Default Schedule Parameters.csv`), normally the packaged defaults tree
the installed package itself carries. Without it, `defaults=None` (the
default), the tree is resolved from the installed package's own location:
`hares.defaults_dir()` returns that path, and a dwelling built with no
`defaults` keyword reads it. An explicit path overrides it, and a
missing, unreadable or incomplete tree at the path it names (the
packaged one included) is a construction error naming the file it
missed: nothing depends on the working directory the process was started
from. An equipment whose load has no column in the schedule file and no
HPXML schedule fractions takes its default profile from the tree. A
schedule generated from the HPXML (`schedule=None`) always reads the
tree's profiles.

## Physics profiles

`SimulationConfig(..., physics_profile="accurate")` selects the physics
fidelity profile. The accepted values are `"accurate"` (the default) and
`"fast"`; an unknown token raises `ValueError` naming both accepted labels,
from the constructor, the setter, `SimulationConfig.from_toml`, and
`Fleet.from_resstock`. The getter returns the configured token and `__repr__`
includes `physics_profile='...'`. `SimulationConfig.to_toml()` always writes
the key explicitly; a TOML config that omits it resolves to `"accurate"`.
In a `SimulationConfig` TOML document (`SimulationConfig.from_toml()` /
`to_toml()`) the key is top-level `physics_profile = "accurate" | "fast"`; a
dwelling or manifest TOML wraps the same config under its `[simulation]`
table, spelled `[simulation].physics_profile`.
There is no environment-variable, CLI, feature-flag, HPXML, or override
selector.

`"fast"` is an explicit typed opt-in that restores the legacy simplified
interior-exchange wiring inside the same solver. **In this release it remains
provisional and unadvertised: the committed measured validation envelope
records legitimate cases above its pre-registered ceilings and the paired
resource campaign does not pass every affected wall/RSS comparison, so
`"fast"` makes no BESTEST, A3, EnergyPlus-parity, or performance claim.**
`"accurate"` remains the correctness default. See
[docs/validation.md](validation.md) for the profile matrix, measured
validation summary, and pre-registered ceilings, and
[docs/PHYSICS_DECISIONS.md](PHYSICS_DECISIONS.md) for the exact interior
exchange and each Fast simplification's equation, rationale, and limits.

`Dwelling.resolved_model()["physics"]` and
`DwellingBlueprint.validate()["physics"]` return the built solver's effective
read-back as a `ResolvedPhysicsDict` with exactly four string keys:

| Key | Values |
|-----|--------|
| `profile` | `"accurate"`, `"fast"`, or the readback-only `"experimental_script_f"` |
| `interior_longwave` | `"star_mesh_exact_t4"`, `"star_mesh_linearized_293k"`, or the readback-only `"script_f_experimental"` |
| `interior_convection` | `"tarp_per_step"` or `"ashrae_simple_frozen"` |
| `window_interior_convection` | `"iso_15099"` or `"static_u_factor_film"` |

The nested dict is populated from the built solver metadata after plan
validation, not from the requested flag alone: a zero-eligible category (for
example, a dwelling with no exterior windows) reports its effective
`"star_mesh_linearized_293k"`, `"ashrae_simple_frozen"`, or
`"static_u_factor_film"` fallback while `profile` stays the requested token.
There is no duplicate top-level `physics_profile` key on the read-back. The
experimental ScriptF construction (not a persisted profile) reports its
readback-only identity and refuses checkpoint/restore.

`Fleet.from_resstock` accepts a keyword-only `physics_profile="accurate"`,
parsed through the same `PhysicsProfile` parser and threaded to every built
home; an unknown token raises `ValueError` naming both labels. Every
aggregating fleet is homogeneous: `Fleet.from_buildings`,
`SteppableFleet.from_configs`, and the Python wrappers/runtimes that combine
one result reject mixed profiles with `ValueError` naming the first differing
pair of homes and profiles, before partial preparation errors are returned.
`VecDwellingGymEnv` is
explicitly exempt because its environments are independent instances that are
not aggregated. Separate fleets may carry different profiles; a fleet never
silently filters homes, and `SimulationPlan` carries one `SimulationConfig`
(and therefore one profile) across all segments.

**Provenance, replay, and pickle:** the profile travels solely through
`SimulationConfig` (no duplicate `physics_profile` field on `RunResult` or
`Provenance`). `result.provenance.config.physics_profile` reports it,
`result.export_replay(...)` writes it explicitly in `replay.toml`, and
pickling a dwelling preserves it through the same config. An older replay
export whose `replay.toml` has no `physics_profile` key replays under the
`"accurate"` default; such old exports are documented as not guaranteed exact
under a newer engine. `SimulationPlan(..., physics_profile=...)` preserves
one profile across its segments and rejects an invalid token with
`ValueError`.

**Checkpoint and fleet-snapshot exceptions:** a checkpoint carries
`format_version = 45` and a required top-level `physics_profile`. A
same-profile full restore through `load_state`, `load_state_with_runtime`,
or `restore_state` continues bitwise and, when re-saved with the same codec (including the default JSON path), re-saves the same checkpoint bytes;
`restore_building_state` is the segment-continuation contract (keeping the
target's live equipment and resetting the clock) and applies the same profile
gate before mutation. A cross-profile restore through any of those paths or a
pickle rebuild raises `HaresSimulationError` naming the building, both
profiles, and the remediation before any mutation. `SteppableFleet.restore_state` from a snapshot captured
under another profile raises `ValueError` before any dwelling or the fleet
clock changes, and its snapshot bytes carry the source profile. An invalid
profile token raises `ValueError` on `SimulationConfig`, `Fleet.from_resstock`,
and `SimulationPlan`. Raw `ThermalSnapshot` schema-11 migration is
asymmetric and is not a bidirectional cross-profile rejection: a Fast raw
snapshot restored directly into an Accurate solver is zero-filled at the new
window columns and accepted as legacy, while an Accurate raw snapshot into a
Fast solver fails on input length; the checkpoint's top-level profile gate is
the compatibility boundary, and no checkpoint-level legacy compatibility
across profile layouts is claimed. `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays
`11`, `HARESFS\0 ENVELOPE_VERSION` stays `4`, and the runtime sidecar stays
`2`.

## DC-coupled hybrid PV and battery

A battery can carry a DC-coupled PV array behind its own shared AC inverter.
The nested `dc_pv` block is a DC-only subset of the PV config: it accepts the
same `shading`, `iam`, `bifacial` and `soiling` models as a standalone `PV`
(`soiling` accepts a `PvSoilingConfig`, a dict with `PvSoilingConfig` keys
such as `cleaning_threshold_mm` / `loss_rate_per_day` / `rain_accum_hours`, or
the engine's SI `SoilingConfig` keys), plus `arrays` for multi-orientation
sub-arrays (a `dc_pv` and config-override feature; standalone Python `PV(...)`
takes a single `tilt`/`azimuth`), while rejecting AC-only PV fields at
construction (see [equipment/pv.md](equipment/pv.md)):

```python
from hares import Battery, Dwelling, GridServiceConfig, PvSoilingConfig, SimulationConfig

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
)
dw.initialize()

hybrid = Battery(
    "Hybrid",
    capacity_j=48_600_000,
    max_charge_w=11_500,
    max_discharge_w=11_500,
    dc_pv={
        "capacity_w": 8_000.0,
        "tilt_deg": 20.0,
        "azimuth_deg": 180.0,
        "iam": {"model": "martin_ruiz"},
        "bifacial": {"model": "opposite_surface", "bifaciality_factor": 0.8},
        "soiling": PvSoilingConfig(cleaning_threshold_mm=6.0, loss_rate_per_day=0.0015),
    },
    inverter_ac_limit_w=5_000.0,   # the shared inverter's AC ceiling
    dc_dc_efficiency=0.99,         # PV DC to cell; 0.98 reproduces DiOrio et al. 2018 Table 1
    bms_mode="Manual",             # or a typed object, e.g. {"SelfConsumption": {...}}
    grid_export_rule="SolarOnly",
)
dw.add_battery(hybrid)
```

A `dc_pv` block requires a positive `inverter_ac_limit_w`; both
`inverter_ac_limit_w` and `dc_dc_efficiency` are rejected on an AC-coupled
battery. The read-only `dc_pv` getter returns a fresh copy each read, so
mutating it cannot change the equipment. A dynamically added or replaced
hybrid preflights and registers its array's irradiance surfaces (including
the opposite-facing rear surface of an `opposite_surface` bifacial array)
through `add_battery` / `add_equipment` / `replace_equipment`, and removing it
releases them.
The configuration and physics are described in
[equipment/battery.md](equipment/battery.md).

A whole-premise export ceiling is declared on the grid service, independent
of a device's own `PV.export_limit_w`:

```python
config = SimulationConfig(
    start_time="2024-06-01T00:00:00",
    duration=86_400,
    grid=GridServiceConfig(site_export_limit_w=0.0),  # strict zero-export
)
```

`site_export_limit_w` defaults to `None` (uncapped) and must be finite and
non-negative. A DC-coupled hybrid, or any declared site limit, runs the
coordinated load-first pipeline: the pack charges from the shared DC bus,
standalone arrays keep solar priority, and the premise net export stays at or
below the limit.

## Electrical sub-buses and inline UPS bypass

Every electrical equipment constructor accepts `electrical_bus_id` (a
non-negative integer, or `None` for the main utility service bus): the bus its
electrical port is wired to. A non-main bus is a backed sub-bus behind an
inline UPS or another island source. `Dwelling.equipment()` reports each runtime
equipment's resolved bus as the read-only `Equipment.electrical_bus_id` (`0`
is the main bus). The equipment wrappers' integer ID keywords (`zone_id`,
`electrical_bus_id`, `backed_buses` elements, and `boiler_loop_id`) accept a
real integer, or `None` where the keyword is optional, and reject Python `bool`
with `TypeError` rather than coercing `True`/`False` to `1`/`0`.
`EquipmentDescriptor.zone` and the `PortDeclaration` ID arguments (`bus_id`,
`zone`, `loop_id`, `node_id`, and `domain_id`) follow the same rule, as do
`StepPorts` write IDs and `Signal.non_hvac_zone_input(zone=...)`.

A battery's `backed_buses` names the buses its inverter feeds during a
utility outage (`None` backs every declared bus: a whole-home source), and
`bypass_mode=True` makes it an inline UPS: while its input bus is live, its
downstream backed loads pass through with zero AC pack discharge, and on
input loss it islands its backed buses on stored energy. The bypass path
declares its continuous active-power rating as `pass_through_limit_w` [W]: a
downstream load above it fails the step closed with a typed invariant error
before any state-of-charge mutation. `bypass_efficiency` (in `(0, 1]`) books
the pass-through loss; `None` models an ideal switch. `bypass_charge_limit_w`
caps the utility AC recharge (`None` recharges up to `max_charge_w`, `0.0`
disables AC recharge). The UPS composes with a DC-coupled `dc_pv` array and
the dwelling's resolved `ElectricalService`.

```python
from hares import Battery, IslandTransfer

ups = Battery(
    "InlineUps",
    capacity_j=5.0e7,
    max_charge_w=5_000.0,
    max_discharge_w=5_000.0,
    electrical_bus_id=None,          # the UPS input sits on the main bus
    backed_buses=[1],                # its output feeds sub-bus 1
    bypass_mode=True,
    pass_through_limit_w=5_000.0,
    bypass_efficiency=0.95,
    bypass_charge_limit_w=0.0,       # no utility AC recharge
    island_transfer=IslandTransfer.immediate(20.0),
    dc_pv={"capacity_w": 4_000.0, "tilt_deg": 20.0, "azimuth_deg": 180.0},
    inverter_ac_limit_w=5_000.0,
)
dw.add_battery(ups)
```

`island_transfer` controls how the inverter transfers onto an island when
the utility drops. `IslandTransfer.step_lag()` (the default) forms the island
one step after the outage, the documented legacy lag.
`IslandTransfer.immediate(switchover_ms)` forms the island on the outage's
own step, after the declared delay in milliseconds (finite and `>= 0`; the
delay must fit within one timestep). The value is frozen and hashable:
`step_lag()` and `immediate(...)` are the only constructors, and
`switchover_ms` and `is_immediate` are read-only. A battery's
`island_transfer` getter returns the declared value.

`Dwelling.latest_env()` carries a `grid_buses` list on a multi-bus dwelling
(absent on a single-bus dwelling, whose dict is unchanged): one entry per
declared bus, main first, with `bus_id`, `voltage_pu`, `energized`,
`islanded`, and `energized_fraction`. An `Immediate` transfer records the
partial step as `energized_fraction < 1.0`, and the per-bus
`Bus {id} Switchover Unserved Energy (J)` output column (with
`Variable.sampling == "interval-total"`) records the active energy the bus's
loads could not consume over the transfer delay. The outage accounting and
the per-bus output columns are described in
[outage-behavior.md](outage-behavior.md).

## Electrical service and panel headroom

The dwelling's electrical service is resolved once at assembly and then
lives on the dwelling. `Dwelling.resolved_model()["electrical_service"]`
and `DwellingBlueprint.validate()["electrical_service"]` both return the
same uniform seven-key `ResolvedElectricalServiceDict`: `phase`,
`line_to_neutral_v`, `line_to_line_v`, `standard`, `busbar_rule`,
`main_breaker_a` and `busbar_rating_a`. The shape is always the full table
(absent optionals are `None`), never collapsed to a preset string.

The launch resolution follows wholesale precedence: an explicit
`GridServiceConfig(service=...)` wins without merging any HPXML field;
otherwise a single HPXML `<ElectricPanels><ElectricPanel>` supplies
`<MaxCurrentRating>` (decimal integer strings such as `"200.0"` accepted)
and `<Voltage>` (`120` selects a 120 V single-phase service, `240` or
absent selects split phase), with `busbar_rating_a` always left `None`.
An absent panel set keeps the North American split-phase default with no
declared breaker; multiple panels leave `main_breaker_a` unset and record a
structured warning.

`Telemetry.panel_headroom_w` [W] and `Telemetry.panel_headroom_va` [VA]
report the instantaneous margin below the declared main breaker at the
current aggregate solved nets and raw utility voltage:

- `panel_headroom_va` is `S_cap - hypot(P, Q)`, bidirectional and negative
  on import, reverse-power export or reactive overload.
- `panel_headroom_w` is the further active import at fixed reactive power
  before the apparent-power circle, `NaN` when `|Q| > S_cap`.
- Both are `NaN` before the first completed step, without a declared main
  breaker, or on negative or non-finite inputs (taking precedence even during
  a utility outage); otherwise both are exactly `0.0` during a raw utility
  outage (`voltage_pu == 0.0`).

The same values are available on `ObservationPlan` as `panel_headroom_w`
and `panel_headroom_va` (units `"W"` and `"VA"`), readable immediately
after checkpoint restore, fleet snapshot restore or a live service change
between steps. The instantaneous reference is 100% of the declared main
breaker rating; NEC 2023 and UL 489 apply the 80% factor only to sustained
loads of three hours or longer, so the continuous planning margin is a
caller's explicit decision rather than a hidden derate in these channels.
SI-prefixed field hints (`panel_headroom_kw`, `panel_headroom_kva`) are
rejected with the canonical field name and SI unit label.

Two runtime mutation methods update the live service atomically:

```python
dw.upgrade_panel(200, busbar_rating_a=200)  # main breaker, optional busbar
dw.set_electrical_service("iec_single_phase_230v")  # preset or full table
```

`upgrade_panel` leaves an existing busbar rating untouched when
`busbar_rating_a=None`, so a smaller existing busbar fails closed instead
of being silently raised; both methods validate the full candidate before
any state changes. `upgrade_panel` rejects Python `bool` ampacities with
`TypeError`; service-table validation rejects them in
`set_electrical_service` with `ValueError`. A no-op mutation records no
replay blocker. Effective changes reach installed
equipment, dynamically added or replaced equipment, and
`estimate_pv_capacity` without a `service` override, and are persisted in
checkpoints and `SteppableFleet` snapshots (`CHECKPOINT_VERSION` 45).

Both mutations pre-flight the candidate read-only against every installed
unit before committing. A resistance water heater whose retained
`branch_circuit` conflicts with the candidate's phase or voltage fails
closed with `HaresEquipmentError`, and a branch-relevant change surfaces
its branch adequacy warnings through `take_warnings()`. An ampacity-only
change (`upgrade_panel`, or any service whose phase, voltages and standard
are unchanged) runs the same compatibility check but emits no duplicate
adequacy warnings. A custom equipment's read-only
`validate_electrical_service` hook runs in the same pre-flight: raising an
exception propagates its original type, arguments and traceback, and leaves
the dwelling, installed equipment, warning log and replay blockers
untouched. Restoring a full checkpoint with `load_state` (or a fleet
snapshot restore) validates the checkpoint's service against the restored
equipment state under the same rules and rolls back equipment and actors
atomically on rejection; warnings produced during restore validation are
discarded because the checkpoint's saved warning log is authoritative, so a
resumed run's warnings match the continuous run's.

## Time

Every output row's `Time` is an Arrow `Timestamp(Millisecond, None)`:
the **naive local standard time** at the interval's start, a step's
start for a timestep report or a period's nominal start for a
reporting-period frequency, and nothing else. `Time` is one convention
across the whole surface: a frame's column, a step's `timestamp` and the
environment's `current_time` all carry the same local wall clock, as
naive values with no time zone attached.

To recover the UTC instant, apply the site's standard-time UTC offset,
carried in the output schema's metadata as `hares:utc_offset_s` (decimal
seconds, negative west of Greenwich): `UTC = Time - hares:utc_offset_s`.
For a site at UTC-7 the metadata is `-25200`, so local midnight is
`07:00Z`. A non-`Timestep` report additionally carries a `Step Count`
column and, for each nullable variable, a `<name> [valid steps]` column
counting the steps that contributed a value.

`step()`'s dict carries `"timestamp"` as a naive `datetime` equal to the
row's `Time`. Per-zone temperatures ride the step dict under
`"Temperature - {label} (C)"` using the dwelling's ZoneMap labels: legacy
single-zone homes keep `Indoor`, `Attic`, and `Zone_N`, and multi-zone
homes use each zone's unique display name or canonical key; `Dwelling.step`,
the batch step, and `SteppableFleet.step` share the same dwelling-owned
label cache. This shared label contract is the versioned replacement for the
former `zone_id.0 == 0` special case that emitted `Temperature - Zone_1 (C)`
for the first zone; the release notes record the key migration for callers.
A schedule row maps to a step by the step's local time of
year divided by the step length, over a 365-day year: dates after
February 28 in a leap year take their non-leap ordinal. The local time
is the step's civil time under the run's resolved daylight-saving rule:
an explicit `civil_timezone` (a validated IANA zone) reads the schedule
through that zone's civil clock, `daylight_saving = "off"` keeps the
standard-time ordinal all year, and otherwise a home declaring
`<DSTObserved>true</DSTObserved>` in its HPXML shifts the schedule by
one hour inside its daylight-saving window. The config's
`daylight_saving` field selects between the default `"hpxml"` mode (the
home's declaration decides) and `"off"`; setting `civil_timezone`
together with `daylight_saving = "off"` is rejected at construction.
The annual addressing above is what an index-only or generated schedule
gets. A schedule CSV with a `timestamp` or `time` column is addressed
differently: its rows are addressed by the seconds elapsed from the
file's first timestamp, not by the calendar. Rows carrying UTC offsets
are addressed by true elapsed instants; naive rows by elapsed local
standard-time wall-clock seconds, with no DST rules inferred. The
addressing is cyclic past the file's own span, and a file that cannot
cover the run reports a single `"schedule"` warning at initialization.
See [Schedule Sources](schedule-sources.md) for the full contract.

The weather is read by calendar date under the EnergyPlus typical and
actual year rules (the config's `weather_year`, `typical` by default):
a typical file is addressed by month, day and hour whatever its years,
a run past Dec 31 wraps to Jan 1 of the file, and a Feb 29 the file has
no records for is **not simulated** (the typical rule over a leap-year
run): no row is labelled Feb 29, the clock steps from the last step of
Feb 28 to Mar 1 00:00, the day types of the later dates stay the
calendar's own weekdays, and a run's step count is the calendar's less
the skipped day's. An `actual` year run must lie inside the file's own
dated records. (The schedule's February 29 note above now applies only
to a typical file that has Feb 29 records, which a leap-year run reads;
the day is otherwise not simulated.)

```python
from datetime import datetime

import hares
from hares import Destination, Dwelling, ReportSpec, Selection, SimulationConfig

dw = Dwelling.from_hpxml(
    hpxml="tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/building.xml",
    schedule="tests/fixtures/parity/cz2a_gas_furnace_ac_res_wh/schedule.csv",
    weather="data/examples/USA_CO_Denver.epw",
    config=SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=6 * 3600,
        time_res=3600,
        reports=[ReportSpec("frame", Selection.verbosity(1), Destination.memory())],
    ),
    defaults=hares.defaults_dir(),
)
dw.initialize()

result = dw.simulate()
first = result.reports[0].table()["Time"][0]  # a naive datetime: the local wall clock
assert first == datetime(2023, 1, 1, 0, 0), "the first Time is start_time's wall clock"
```

## External weather ticks

A dwelling or fleet can run without a weather file from an
`ExternalWeatherConfig`: an explicit `SiteLocation`, an
`AnnualClimateSummary`, and an optional assembly-only `initial_weather`
`WeatherTick`. The same config is accepted directly wherever a weather input
is accepted (`Dwelling.from_hpxml`, `DwellingBlueprint.from_hpxml`,
`DwellingConfig`, `SteppableFleet.from_hpxml_batch`) or wrapped as a
`ParsedWeather` with `ParsedWeather.from_external(config)`.

```python
from hares import (
    AnnualClimateSummary,
    ExternalWeatherConfig,
    SiteLocation,
    SimulationConfig,
    WeatherTick,
    Dwelling,
)

site = SiteLocation(
    latitude_deg=39.83,
    longitude_deg=-104.65,
    elevation_m=1650.0,
    utc_offset_h=-7.0,
)
climate = AnnualClimateSummary(
    annual_mean_temp_c=10.0,
    annual_temp_amplitude_c=12.0,
    annual_mean_wind_speed_m_s=3.0,
    ashrae_622_wsf=0.35,  # required only when the building's ventilation needs it
    sky_model="clark_allen",
)
external = ExternalWeatherConfig(site, climate)
dw = Dwelling.from_hpxml(
    "building.xml",
    None,
    external,
    config=SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=3600,
        time_res=900,
        warmup=None,  # external weather supports disabled warm-up only
    ),
)
dw.initialize()
tick = WeatherTick(
    dw.current_timestamp_unix_s(),
    outdoor_drybulb_c=5.0,
    outdoor_rh_frac=0.6,
    ghi_w_m2=0.0,
    dni_w_m2=0.0,
    dhi_w_m2=0.0,
    wind_speed_m_s=2.0,
    pressure_kpa=101.325,
    dew_point_c=-5.0,  # authoritative moisture input; RH is not reconciled
    sky_temp_c=-30.0,
    opaque_sky_cover=0.0,
)
dw.step(weather=tick)
```

`WeatherTick` takes the seven required observations by position or keyword and
the four optional authoritative fields as keywords. A supplied `dew_point_c`
is the single authoritative moisture input: humidity ratio derives from it
through the exact ASHRAE saturation curve, it is preserved verbatim, and
`outdoor_rh_frac` remains observed without reconciliation. When omitted,
humidity derives from `outdoor_rh_frac`; omitted `pressure_kpa` derives from
the site's ISA pressure and omitted `sky_temp_c` derives from the sky model
and opaque sky cover. `opaque_sky_cover` is in tenths, `0..=10`; omitted
means clear sky (`0`). Every field is validated fail-closed against the
weather parsers' physical bounds (including `dew_point_c` in `[-100.0,
55.000000001]` C and within 1e-9 C of dry bulb), and `bool` is
rejected with `TypeError` for `int` timestamps. `AnnualClimateSummary` takes
the annual mean temperature, half-swing amplitude, and required annual mean
wind speed, plus optional `ashrae_622_wsf`, `ground_phase_day`, and
`sky_model` (`"clark_allen"`, `"berdahl_martin"`, `"brunt"`, or `"idso"`).
`ExternalWeatherConfig` accepts a `SiteLocation`, a fully populated
`SiteLocationOverride`, or a dict with the four resolved site keys.

The run's clock helpers expose the exact UTC epoch second a tick must carry:
`Dwelling.current_timestamp_unix_s()`, `SteppableFleet.current_timestamp_unix_s(
dwelling_index=None)` (the aligned common instant when the index is omitted),
and `SteppableFleet.aligned_current_timestamp_unix_s()`. The epoch is
independent of any civil daylight-saving display offset. External-weather
dwellings require a fresh tick on every step; a file-backed dwelling treats a
supplied tick as a one-shot override and reverts to the file on the next step.
Missing, invalid, stale, or future ticks fail closed before any state mutation
and leave the next call retryable. Exact file-row parity requires the row's
dew point (authoritative, with no RH reconciliation) plus the effective
pressure and sky temperature where applicable; non-tick channels (ground,
water mains, infiltration climate, and the sky model) remain the external
climate models.

`Dwelling.step(weather=...)` accepts a `WeatherTick`, a `WeatherBatch` holding
exactly one tick, or `None`. `SteppableFleet.step(weather=...)` accepts a
broadcast `WeatherTick`, a sequence of per-premise `WeatherTick` values, a
`WeatherBatch`, or `None`; `SteppableFleet.step_into_buffers(...,
weather=...)` accepts the same forms and validates the batch's channels
against every output, `voltages_pu`, and `actions` buffer before anything
mutates. Fleet weather is validated for the whole fleet before any premise
mutates: one invalid tick rejects the call with zero partial state mutation
and no latched `terminal_error`, and a retry with valid ticks succeeds.
Inactive premises (already failed by a panic or ended by a latched
`terminal_error`) are skipped without blocking active premises, while a tick
supplied for an inactive premise still undergoes physical validation.

A `WeatherBatch` is the fleet form that copies its channels allocation-free per step: one scalar UTC epoch plus
1-D `float64` buffer channels in `WeatherTick` field order (six required and
optional `pressure_kpa`, `dew_point_c`, `sky_temp_c`, `opaque_sky_cover` in
tenths, `0..=10`, omitted meaning clear sky (`0`)).
Every channel must be native aligned C-contiguous `float64` of the same shape
`[N]`; channels must not overlap each other or any output/voltage/action
buffer in `step_into_buffers`. Values are validated at construction and again
when a step copies them into the dwelling's or fleet's reusable Rust scratch
buffer with the GIL held; no raw buffer pointer is read with the GIL released.
A batch is bound to its one scalar UTC epoch (`timestamp_unix_s` is
immutable): for each successive step build a fresh `WeatherBatch` carrying the
next step's epoch, reusing or mutating the same backing arrays to fill it.
Reusing the same batch object with mutated arrays is valid only for a
same-epoch retry or restore.

Fail-closed entry points: `Dwelling.simulate` (and `Dwelling::simulate`),
`SimulationEngine::run`/`run_dwelling`, caller-driven warm-up,
`Fleet.simulate`/`Fleet::simulate`, `resample_weather`, and non-disabled
warm-up refuse an external-weather input before any mutation. Tick-stepped
external runs finalize with `finish()`. A run that used any `WeatherTick`,
including a one-step file-backed override, is not replayable from an export,
even with a recorded script, because the manifest carries no tick history.

## Equipment zones

Every HVAC unit, water heater and ventilation unit resolves to a zone at
assembly; an unresolved zone fails when the dwelling is built.

- HVAC equipment (furnaces, boilers, baseboards, air conditioners, heat
  pumps, ideal HVAC), dehumidifiers and ventilation serve the zone given by
  `zone_id` or an HPXML/manifest zone binding. A single-zone dwelling falls
  back to its conditioned zone when the binding is omitted; every such unit
  in a multi-zone dwelling requires an explicit binding and fails closed
  without one.
- Water heaters need a `zone_id` (or, from HPXML, a `Location`). The
  Python water heater classes take it as a required keyword argument, so a
  heater built without one raises `TypeError` at construction. HPXML
  locations with no modeled zone ("other heated space", "other
  multifamily buffer space", "other non-freezing space", "other housing
  unit", "other exterior", "outside") run against that location's ambient
  air: the OS-HPXML indoor/outdoor blend with its temperature floor, and a
  wet-bulb from the blended humidity ratio for heat pump water heaters.
  Their standing losses leave the model there instead of heating a zone.
  Blending the humidity ratio conserves water vapour; OS-HPXML averages
  the two relative humidities instead. On a winter hour (22 °C / 40 % RH
  indoors, 0 °C / 80 % RH outdoors, "other heated space" at its 20 °C
  floor) HARES's evaporator inlet is 3.8 K lower in wet-bulb (11.3 °C
  against 15.1 °C) and the heat pump water heater's COP is 9.3 % lower
  than under OS-HPXML's rule (the
  `hpwh_winter_cop_under_the_vapour_conserving_blend_against_the_rh_average`
  test in `hares-equipment`).

## Resolved zone metadata

The resolved, environment, and telemetry read-backs name their zones the
same way, so a consumer can tell conditioned living zones from
unconditioned spaces (attics, garages, foundations) without re-deriving the
rule. The output-label and step-key read-back is `Dwelling.zones`, described
under "Multi-zone configuration and read-back" below.
`Dwelling.resolved_model()` and `DwellingBlueprint.validate()` carry a
`zones` list sorted by ascending
zone id, one entry per zone with its `id`, canonical `name`
(`"Indoor"` for the conditioned zone, `"Zone<N>"` otherwise), `zone_type`
label, `is_conditioned` flag, assembled `volume_m3` and resolved
`floor_area_m2` (`None` when the HPXML geometry resolution neither
declares nor derives one). The same identity
rides `Dwelling.latest_env()["zones"]` (`zone_type` and `is_conditioned`
looked up by id from the resolved model) and `Telemetry.zone()`, whose
`ids`, `zone_types` and `is_conditioned` vectors align index-for-index
with `names` and the per-zone `temperature_c`. HPXML parsing merges a
conditioned attic, garage or foundation into the conditioned zone; an
explicitly modelled manifest zone is conditioned only when it is an indoor
zone declared `conditioning = "conditioned"`; `conditioning = "conditioned"`
on an attic, garage, or foundation manifest zone is rejected at validation,
so `is_conditioned` is never true for a non-indoor manifest zone. Every
configured inter-zone doorway is reported under
`resolved_model()["doorways"]` with its `connection_id`, modelled `zone_a`
and `zone_b` zone ids, and the resolved design-day `sizing_open_fraction`
(`0.0` for a closeable interior door, the declared fraction for a permanent
archway, or the explicit override).

## Multi-zone configuration and read-back

`DwellingConfig`, `Dwelling.from_hpxml`, and `DwellingBlueprint.from_hpxml`
accept a `zone_manifest` keyword carrying a manifest file path, inline
TOML/JSON text, or a `ZoneManifestDict` mapping (`schema_version = 1`).
Mappings and inline text are validated through the same canonical
`ZoneManifest` schema as the Rust config path, so unknown keys, unsupported
schema versions, duplicate zones, dangling references, and non-finite
geometry fail closed with `ValueError` (`HaresConfigError` for manifest
parser and assembly errors); an inline or mapping manifest fails at
construction, while a path is parsed with the dwelling's inputs. Zone
setpoints are accepted only on conditioned indoor zones, a non-empty manifest
must declare at least one indoor zone, and the overlay is atomic so a rejected
manifest leaves the building unchanged. On a successful overlay the building
conditioned volume and ceiling height are derived from the conditioned indoor
zones, so reclassifying an indoor zone as unconditioned shrinks the conditioned
totals consumed by infiltration, autosizing, and height estimates.
The `DwellingConfig.zone_manifest` getter reports the retained source
(path, or `<content text>` for inline/mapping input).

`Dwelling.zones` returns one `ZoneInfoDict` per modelled zone in ascending
zone-id order: `id`, canonical `key`, the `display_name` used in output
columns and step keys, `kind`, `conditioning`, resolved `floor_area_m2`,
assembled `volume_m3`, and the primary legacy routing `legacy_alias` where
one applies (`None` for a floating unconditioned indoor zone).
`RunMetrics.zone_metrics` maps canonical zone key to `ZoneMetrics` records
(mean/min/max temperature, floor area, conditioning and HVAC service flags,
per-axis comfort and unmet hours, and per-zone envelope loads); join a
`Dwelling.zones` entry to its `RunMetrics.zone_metrics` record by the shared
canonical `key` (its `ZoneInfoDict.key` is the metrics mapping key, and the
record carries the same `zone_key`). Mean, minimum, and maximum zone
temperatures are `None` when the zone recorded no finite temperature sample
rather than a fabricated `0.0 C`. Per-zone envelope loads use
`ZoneEnvelopeLoadsKwh`, which integrates each zone's envelope columns
including the inter-zone partition and doorway sensible columns and carries
no per-zone `duct_loss_kwh` field (building-level duct loss lives on
`RunMetrics.envelope_loads_kwh.duct_loss_kwh`).
`RunMetrics.worst_zone_unmet_load_hours` is the largest eligible
conditioned zone's unmet-load hours. Floating unconditioned indoor zones and
unconditioned non-indoor attic/garage/foundation spaces report `None` band
metrics and are excluded from the dwelling summaries; the top-level
`RunMetrics.comfort_hours` and `RunMetrics.unmet_load_hours` are the
conditioned-floor-area weighted mean over eligible conditioned zones (those
with finite setpoint data), matching the eligible-zone rule above.
`FleetResult.zone_metrics` nests the same per-zone records by building id
and zone key for homes that requested metrics, without changing the `homes`,
`aggregate`, or `covered_weight` tables. Reading it with duplicate building
ids carrying metrics raises `ValueError` rather than silently dropping one
home's records.


`RunMetrics` multi-zone table scoring (`metrics_from_table`) requires the
table's `Total Electric Power (kW)` column plus every modelled zone's
`Temperature - {label} (C)` column (emitted from report verbosity 2) and,
for each conditioned zone with a declared setpoint axis, at least one
scheduled or runtime setpoint column for that axis (all per-zone setpoint
columns are emitted from verbosity 7). Missing required columns raise a
`HaresSimulationError` naming the zone, label, and minimum verbosity; a
verbosity-7 report carries every required column and scores bit-identically
to `RunResult.metrics`.
On a multi-zone report the legacy building-wide `Scheduled Heating Setpoint
(C)`, `Scheduled Cooling Setpoint (C)`, `Runtime Heating Setpoint (C)`,
`Runtime Cooling Setpoint (C)`, and `Unmet HVAC Load (C)` columns are present
but null; the per-zone setpoint columns (verbosity 7) and per-zone metrics are
the multi-zone surface, while `Temperature - Indoor (C)` remains the
conditioned-floor-area weighted mean of the conditioned indoor zones only.
`RunMetrics.rows_with_partial_setpoint_data_fraction` is the fraction of
rows where at least one scored setpoint chain/axis carried valid but
non-finite telemetry, counting each row once: the single-zone building-level
chain when present, or on a multi-zone run only conditioned zones with
declared setpoint columns (the legacy chain is ignored). It is `None` when no
scored setpoint surface is configured.

## Ground-coupled foundations

HPXML slab floors and below-grade foundation walls couple two-way to a
compact 2D Kiva ground domain: one deterministic `GroundDomain2D` per
connected foundation group, with the real slab concrete, carpet, whole-slab
insulation and typed wall layers kept in the RC stack and no ISO 13370
fictitious soil layer or equivalent depth. Soil conductivity `k` and
diffusivity `alpha` come from the HPXML `<Soil>` element (`rho * cp = k /
alpha`); OpenStudio's 0.1 Btu/(lb*F) default is not applied on that default
path. The reserved envelope override's
`soil_volumetric_heat_capacity_j_m3_k` replaces that capacity; a present
value must be a finite positive number, and non-numeric, `null`, non-finite,
zero, or negative values fail closed at assembly on
`Dwelling.from_hpxml` and on `DwellingBlueprint.validate()` or `build()`. The
override's
`soil_capacity_mode` names the capacity model: `physical_hpxml` (the
default) keeps the physical HPXML `k / alpha` capacity, while
`energyplus_parity` is an explicit, opt-in parity preset that overrides
only the volumetric heat capacity to the pinned OpenStudio-HPXML
`BaseMaterial.Soil` values written into ResStock/EnergyPlus
`Foundation:Kiva:Settings` inputs (`1842.3 * 418.7 = 771,371.01 J/(m^3*K)`,
not the EnergyPlus IDD object defaults) while retaining the HPXML soil
conductivity. It is for EnergyPlus attribution, not a physical soil
property, and combining it with
`soil_volumetric_heat_capacity_j_m3_k` fails closed naming both fields.
Unknown mode tokens and non-string values fail closed at assembly. Each Kiva
domain owns one burial depth. Connected walls must agree on one burial depth
and connected slabs without walls must agree on one burial depth, both within a
machine round-off envelope; wall-wall and slab-slab conflicts fail closed at
assembly. A connected slab whose resolved burial depth matches the uniform
wall depth times `min(1, wall length / exposed perimeter)` is accepted as the
parser's walkout dilution; any other wall-slab depth mismatch fails closed at
assembly naming the wall, slab, both depths, and the expected depth. When
walls are present the single domain uses the maximum of the uniform wall
depth and all slab depths; explicit per-member-depth Kiva domains are
deferred future work.

Programmatic `Floor` boundaries keep the legacy Kusuda ground driver unless
their exterior zone is explicitly `Outdoor`; the ten active BESTEST fixtures
declare the raised-floor `Outdoor` boundary (ASHRAE 140 Section 7 conformance)
and have no ground coupling. `Dwelling.resolved_model()["boundaries"]` reports each Kiva-coupled
slab and below-grade wall's real layers with `r_source` `"Kiva 2D slab"` or
`"Kiva 2D foundation wall"`, and a boundary without a Kiva driver keeps its
ISO 13370 source label. Weather-history initialization runs once at assembly:
an annual-mean dry-bulb deep-ground steady-state baseline followed by four
30-day implicit lead-in steps covering `start_day - 120` through `start_day`,
each driven by block-averaged daily weather and a seasonally estimated indoor
temperature; non-annual weather history takes an
explicitly labeled approximate harmonic fallback and emits one structured
`WarningLog` entry naming the day count and fallback. Checkpoints and `SteppableFleet` snapshots
persist soil temperatures and pending interface state under
`CHECKPOINT_VERSION` 45 and `THERMAL_SNAPSHOT_SCHEMA_VERSION` 11; in JSON the
two ground-domain temperature vectors are packed little-endian `f64` bit
patterns in padded standard base64, while postcard keeps the plain binary
encoding, and checkpoints written by earlier builds are rejected with a
version-mismatch error. Checkpoints do not persist the soil capacity or its
mode, so a restore must use the same soil override configuration that
wrote the checkpoint.

## Equipment overrides

The `overrides` keyword on `Dwelling.from_hpxml`, `DwellingBlueprint.from_hpxml`
and `DwellingConfig` retypes equipment parameters at assembly, after defaults
and autosizing. A key targets an equipment by class or instance name, applied
in ascending precedence: the wildcard (`all` or `*`), the class name (`"PV"`),
then the instance name (`"PV #2"`), each later layer winning field by field.
An instance key reuses its class's schema: it validates against the same
typed fields the class entry accepts.

`Dwelling.equipment_names()` lists the assembled instance names beside the
separately accepted class names. A class with several units is canonically
numbered (`"PV #1"`, `"PV #2"`, ...), and a single-instance unit added
through a blueprint may carry a custom instance name instead (the equipment
object's `name` argument, which becomes the spec's `instance_name`). Keys
match class and instance names, never a `SystemIdentifier`. An unknown key
(a numbered name on a single-unit home, an ordinal past the last unit, a
removed unit) or a key that collides with a reserved override key (`all`,
`*`, `envelope`) or matches multiple ambiguous targets fails closed with
`HaresEquipmentError` naming the key.

The reserved `"envelope"` key configures envelope scaling and foundation
ground coupling rather than equipment. Its optional
`soil_volumetric_heat_capacity_j_m3_k` entry [J/(m^3*K)] overrides the
physical HPXML soil volumetric heat capacity (`k / alpha` from the HPXML soil
conductivity and diffusivity) used by every compact 2D ground domain. Absent,
the physical HPXML value governs; `null`, non-numeric, non-finite, zero, or
negative values fail closed at assembly with an error naming the field. Its
optional `soil_capacity_mode` entry accepts `physical_hpxml` (default) or
`energyplus_parity`, which resolves to the pinned OpenStudio-HPXML
`BaseMaterial.Soil` preset (`771,371.01 J/(m^3*K)`) written into
ResStock/EnergyPlus `Foundation:Kiva:Settings` inputs, not the EnergyPlus
IDD object defaults, while keeping the HPXML conductivity; combining it with
`soil_volumetric_heat_capacity_j_m3_k` fails closed naming both fields, and
unknown tokens or non-string values fail closed naming the mode field. Both
`Dwelling.from_hpxml` and `DwellingBlueprint.from_hpxml` accept it.

```python
from datetime import timedelta
from hares import Dwelling, SimulationConfig

dw = Dwelling.from_hpxml(
    "building.xml",
    None,
    "weather.epw",
    config=SimulationConfig(start_time="2023-06-01", duration=timedelta(days=1)),
    overrides={
        # Reaches both arrays.
        "PV": {"capacity_w": 6000.0, "export_limit_w": 2000.0},
        # Replaces the capacity and export cap of the second array alone.
        "PV #2": {"capacity_w": 4000.0, "export_limit_w": 500.0},
    },
)
dw.initialize()
# PV #1: 6000 W nameplate, capped at 2000 W. PV #2: 4000 W, capped at 500 W.
```

## Typed equipment configs and live roster changes

Every typed equipment config class can enter a roster from Python:

- `DwellingBlueprint.add_equipment(obj)` adds a unit before `build()`, after
  `remove_equipment` / `remove_equipment_by_end_use` clears the unit it
  replaces.
- `Dwelling.add_equipment(equipment)` adds a unit to the live roster, before the
  first step and mid-run.
- `Dwelling.replace_equipment(name, equipment, *, transfer_state=False)`
  replaces the named live unit, initializing it fresh from the supplied
  configuration by default. In a multi-zone dwelling, live equipment addition
  and replacement enforce the same ventilation-fan roster invariants as build
  assembly: at most one fan per zone, one shared balance/direction/recovery
  configuration, and at most one heat-recovery fan, checked against the
  surviving roster when a replacement evicts a fan. Fan additions, removals,
  and replacements also update the solver's per-zone flows, shared recovery
  model, and fan-free mechanical baseline atomically; when a scheduled
  ventilation flow is configured, the affected full-column couplings are
  updated in place while the recovery-independent scheduled-flow variants
  stay invariant. Passing `transfer_state=True` preserves supported
  first-law continuity from the evicted unit before the roster commits: a
  storage water heater replacement carries the volume-weighted mean tank
  temperature and draw-schedule positions, a battery carries its stored energy
  and pack state (conserving joules across a capacity change with a fresh
  degradation anchor, adopting the replacement's configured connection limits,
  inverter rating, and DER 1547 profile/rating, reconciling its DER 1547 run
  state, and restarting transient output after a hardware or DER configuration
  change), an EV carries its pack and DER state while adopting the replacement
  charger hardware (resetting transient flow and V2L dispatch state when the
  EVSE or pack hardware changes, and re-seeding the built-in driver's SOC
  belief from the replacement's conserved SOC), and an HVAC unit carries
  its live thermostat setpoints and setpoint schedules on the axes both units
  serve (a single-axis replacement reconciles its unserved static partner
  setpoint to the required gap; a dual-axis replacement fails closed on a
  narrow merged pair) while resetting its equipment-local cycle, defrost,
  startup, and lockout timers, sticky control/demand-response state, external
  capacity-fraction cap, disabled-speed state, and stale operational telemetry,
  and preserving the replacement's configured `min_on_time_s` and
  `min_off_time_s`. Thermal and humidity solver state is never perturbed by
  the replacement. A cooking
  range or clothes dryer carries its active cycle clock proportionally onto the
  replacement phase duration, preserving its stochastic random-stream position
  and event-schedule cursors. An unsupported, cross-domain, or cross-appliance
  state (including a battery or EV chemistry change, infeasible SOC bounds,
  removing a latched DER 1547 trip, or HVAC `runtime_setpoints` incompatible
  with the replacement thermostat class or required setpoint gap) raises and
  leaves the dwelling unchanged.

The accepted classes are the union `hares.BlueprintEquipmentInput` for
blueprints and the union `hares.EquipmentInput` for live mutations: all typed
HVAC configs (`GasFurnace`, `ElectricFurnace`, `AirConditioner`, `RoomAC`,
`ASHPHeater`, `ASHPCooler`, `MSHPHeater`, `MSHPCooler`, `GSHPHeater`,
`GSHPCooler`, `IdealHVAC`, `ElectricBaseboard`, `GasBoiler`, `ElectricBoiler`),
all five water heaters (`GasWaterHeater`,
`ElectricResistanceWH`, `HeatPumpWH`, `TanklessWaterHeater`, `IndirectTank`),
both appliance configs (`CookingRange`, `ClothesDryer`), the plug-in
`PortableHeater`, and for live mutations also `Battery`, `PV`, `EV`,
`ProtocolBridge`, and `CustomEquipment`. `MultiHeadMiniSplit` is accepted by
`BlueprintEquipmentInput` only: it may be added to a blueprint before
`build()` and removed from a live dwelling; live add and
replace of a composite fail closed with `HaresEquipmentError` before any
mutation (see
[Multi-head mini-split systems](#multi-head-mini-split-systems)).
The specialized `add_battery`, `add_pv`, `add_ev`, `add_ev_with_driver`,
`add_protocol_bridge`, and `add_custom_equipment` methods keep their existing
signatures and paths.

A typed HVAC, water-heater, appliance, or portable-heater config lowers through
the shared spec pipeline in both entry points: defaults and DX resolution,
`autosize=True` capacity and tank sizing, live fluid-loop allocation (an
`IndirectTank` is coupled to a declared boiler fluid loop and never invents
one), and schedule injection. `Battery`, `PV`, `EV`, `ProtocolBridge`, and
`CustomEquipment` keep
their specialized construction and host-equipment paths. Each accepted live
mutation refreshes `Dwelling.resolved_model()` (including `hvac_controller`,
`der_1547`, and `inverter_capacity_va`), `Dwelling.hvac_stage_table()`, and
the live port table; a rejected mutation leaves the dwelling unchanged. A
mid-run change may introduce a new `Thermal`, `Humidity` (including dynamic-duct heating), or
non-conflicting `Fluid` port, and introduces a new end use while the active
report schema stays frozen and `RunMetrics` end-use accounting evolves.
Removing or replacing equipment invalidates observation plans compiled
against its old `EquipmentId`; recompile with
`Dwelling.observation_plan(fields)`.
Checkpoints restore onto the same equipment roster and report/metrics layout
they were saved with; reconstruction onto a different roster or output layout
is not supported. Restored equipment may extend the live thermal and humidity
port layout to match its checkpointed declarations. Live HVAC autosizing sizes
against an assembly-reference clone whose runtime warm starts (exterior-skin and
interior-surface temperatures and per-step coupling caches) reset to their
construction-time values, so a unit added or replaced after warmup or stepping
matches blueprint assembly bitwise.

Heat-pump heater wrappers `ASHPHeater` and `MSHPHeater` expose keyword-only
`cop`, `hp_lockout_temp_c`, and `er_lockout_temp_c`; `cop` maps to the `COP`
rating kind and conflicts with `hspf`, `rating`, or `stage_eirs`.
`GasWaterHeater`, `ElectricResistanceWH`, and `HeatPumpWH` expose
`ua_w_per_k` (finite and positive) and `jacket_r_value_m2_k_w` (finite and
non-negative). `GSHPHeater` and `GSHPCooler` expose the ground-loop borehole
geometry and circulation-pump parameters. `CookingRange` accepts gas,
electric, and induction declarations (`fuel_type`, `is_induction`), and
`ClothesDryer` accepts gas and electric/heat-pump declarations (`fuel_type`,
`vented`, `combined_energy_factor`); both accept annual energy, power/timing,
and gain overrides. `PortableHeater` takes a required positive finite
`rated_power_w` plus optional `radiant_fraction` (default `0.0`, in `[0, 1]`),
`local_setpoint_c`, `deadband_c` (default `1.0`), `initial_on` (default
`false`), `zone_id`, and `electrical_bus_id`; `rated_power_w`,
`radiant_fraction`, `local_setpoint_c`, and `deadband_c` reject Python `bool`
with `TypeError`, as do `zone_id` and `electrical_bus_id`; it models a
plug-in resistance heater as a `PLUG_LOADS` internal gain with a
pure-resistance `V^2` ZIP row, unity Joule heating split into convective and
radiant gains, and no central
HVAC, window-interlock, or seasonal COP participation. Its replacement is
`Fresh` only: `replace_equipment(..., transfer_state=True)` fails closed. The
physics is described in [equipment/hvac.md](equipment/hvac.md),
[equipment/water-heater.md](equipment/water-heater.md), and
[equipment/loads.md](equipment/loads.md).

## Multi-head mini-split systems

A multi-head mini-split (`Multi Head Mini Split`) is one shared variable-speed
outdoor condenser serving `N >= 2` indoor heads on unique conditioned indoor
zones. The Python API is three strictly typed objects re-exported from
`hares`:

- `MSHPHead(head_id, zone, *, rated_shr, fan_power_w, ...)` describes one
  indoor head. `zone` is a canonical conditioned indoor zone key; the optional
  `zone_id` pins the resolved 1-based zone id and must match the building zone.
  `heating_capacity_w` and `cooling_capacity_w` may be omitted to let the
  dwelling autosize that axis. `airflow_m3_s`, delivery fractions (within
  the full-service `[1.0, 1.01]` rounding envelope in v1), per-head setpoints (`heating_setpoint_c`,
  `cooling_setpoint_c`, `deadband_c`, `min_cycle_time_s`, `min_on_time_s`,
  `min_off_time_s`), `priority`, and `latent_degradation_gamma` are optional.
- `MSHPOutdoorUnit(*, cooling, heating, ...)` describes the shared outdoor
  unit. Each axis declares exactly one of `rating` (optionally beside
  `rated_capacity_w`), `vrf_sys_curve`, or `multispeed_stages`:

  ```python
  outdoor = MSHPOutdoorUnit(
      cooling={"rating": {"kind": "SEER2", "value": 18.0}, "rated_capacity_w": 8000.0},
      heating={"rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0},
      mode_priority="master_zone",
      master_head_id="h_living",
      capacity_allocation="water_filling",
      min_mode_switch_time_s=300.0,
      pan_heater_w=150.0,
      pan_heater_temp_c=0.0,
      design_combination_ratio=1.0,
  )
  ```

  A `rating` axis resolves through the same composition-time defaults bridge
  as the HPXML and manifest surfaces; Python performs no CSV parsing or
  rating conversion. Omit `rated_capacity_w` (and any omitted head
  capacities) to autosize. A `vrf_sys_curve` axis carries `rated_capacity_w`,
  `rated_eir`, and the optional typed curve coefficients (`cap_ft`, `eir_ft`,
  `cap_ft_high`, `eir_ft_high`, `outdoor_temp_boundary_c`, `eir_fplr_low`,
  `eir_fplr_high`, `plf_fplr`, `min_plr`). A `multispeed_stages` axis carries
  at least three non-decreasing `stage_capacities_w`, matching `stage_eirs`,
  a continuous `speed_control_mode`
  (`"multi_speed_interpolated"` or `"variable_speed"`), `plf_cd`, `min_plr`,
  and an optional typed `curves` set. Cooling SHR is governed per indoor
  head (`rated_shr`); outdoor `curves` accept temperature (`capacity_ft`,
  `eir_ft`) and part-load (`plf_fplr`) curves only. `stage_shrs` and
  flow-fraction curves or bounds (`capacity_ff`, `eir_ff`, `ff_min`,
  `ff_max`) are rejected fail-closed on a multi-head axis. The remaining
  outdoor settings carry their typed defaults and are exposed by the object's
  read-only properties:
  `piping_correction_factor_cooling`/`_heating`, `mode_priority`
  (`"load_priority"`, `"zone_count_priority"`, or `"master_zone"` with
  `master_head_id`), `min_mode_switch_time_s`, `capacity_allocation`
  (`"water_filling"`, `"pro_rata"`, or `"priority_order"`), the `defrost_*`
  fields (`defrost_control` as `"on_demand"`, `"timed"`, or `"disabled"`,
  `defrost_strategy` as `"reverse_cycle"` or `"resistive"`, time fraction,
  maximum outdoor temperature, capacity reduction factor, EIR coefficients,
  resistive capacity and `defrost_resistive_zone_fraction`, and the
  discrete-cycle flag). `defrost_power_w` must be `0.0`: the VRF defrost model
  does not use the legacy fixed-power term. The remaining settings are
  `crankcase_heater_w`, `crankcase_max_temp_c`,
  `crankcase_capacity_curve_coeffs`, `pan_heater_w`, `pan_heater_temp_c`,
  `design_combination_ratio`, `cr_curve_cooling`/`_heating`, and optional
  compressor temperature limits `min_oat_compressor_cooling_c` and
  `max_oat_heating_c`.
- `MultiHeadMiniSplit(name, outdoor, heads, *, electrical_bus_id=None)`
  combines the outdoor unit with a list of heads. Construction raises
  `ValueError` for fewer than two heads, duplicate head ids or zones, partial
  delivery fractions, invalid curves or stage tables, an unsupported
  `defrost_resistive_zone_fraction` above `0.0`, and invalid outdoor
  settings. Blueprint assembly raises `ValueError` for unknown or mismatched
  zones, and `HaresEquipmentError` (a `ValueError` subclass) for final
  combination ratios outside the supported envelope after rating resolution
  and autosizing.

```python
from hares import DwellingBlueprint, MSHPHead, MSHPOutdoorUnit, MultiHeadMiniSplit

outdoor = MSHPOutdoorUnit(
    cooling={"rating": {"kind": "SEER2", "value": 18.0}, "rated_capacity_w": 8000.0},
    heating={"rating": {"kind": "HSPF2", "value": 9.0}, "rated_capacity_w": 8000.0},
    mode_priority="master_zone",
    master_head_id="h_living",
)
heads = [
    MSHPHead(
        "h_living",
        "living",
        rated_shr=0.8,
        fan_power_w=30.0,
        heating_capacity_w=3600.0,
        cooling_capacity_w=3500.0,
        priority=1,
    ),
    MSHPHead(
        "h_bedroom",
        "bedroom",
        rated_shr=0.8,
        fan_power_w=25.0,
        heating_capacity_w=2600.0,
        cooling_capacity_w=2500.0,
        priority=2,
    ),
]
system = MultiHeadMiniSplit("Multi Head Mini Split", outdoor, heads)

blueprint = DwellingBlueprint.from_hpxml(
    hpxml,
    schedule,
    weather,
    config,
    defaults=defaults,
    zone_manifest=zone_manifest,
)
blueprint.add_equipment(system)
pre = blueprint.multi_head_stage_table("Multi Head Mini Split")
dwelling = blueprint.build()
post = dwelling.multi_head_stage_table("Multi Head Mini Split")
```

Heads are ordered canonically by ascending resolved `(ZoneId, head_id)`, so
declaration order never reaches the composite model. HPXML
`<HeatPump><extension><MultiHeadMiniSplit>` and `ZoneManifest` /
synthetic-TOML `[[mini_split_systems]]` declare the same system without the
Python objects; the HPXML and manifest schema is documented in
[equipment/hvac.md](equipment/hvac.md). The composite may be added to a
`DwellingBlueprint` before `build()` and removed from a live `Dwelling`
(subject to the same frozen report-schema and metrics-plan rules as other
live roster changes), but `Dwelling.add_equipment` and
`Dwelling.replace_equipment` reject live add or replace of a multi-head
composite with `HaresEquipmentError` before any mutation.

### Multi-head stage-table inspection

`DwellingBlueprint.multi_head_stage_table(name)`,
`DwellingBlueprintRef.multi_head_stage_table(name)` (through
`Dwelling.blueprint()`), and `Dwelling.multi_head_stage_table(name)` return
the typed `MshpStageTable` dict, or `None` when `name` is missing or is not a
`Multi Head Mini Split`. The dict has `cooling` and `heating` outdoor axis
summaries and an ordered `heads` list. Each axis summary carries `model`
(`"vrf_sys_curve"` or `"multispeed_stages"`), `rated_capacity_w`,
`rated_eir`, `stage_capacities_w`, `capacity_ratios`, `stage_eirs`,
`speed_control_mode` (Python literal token or `None`),
`curve_summary` (the VRF curve fields or `None`), and `autosize`. Each head
entry carries `head_id`, `zone_key`, `heating_capacity_w`,
`cooling_capacity_w`, `rated_shr`, `fan_power_w`, and `priority`. Before the
build, an outdoor axis whose own capacity is pending autosizing reports empty
`stage_capacities_w`, `rated_capacity_w = 0.0`, `rated_eir = None` and
`autosize = True` while its stage ratios are already
populated; a head whose capacity is pending reports `0.0` placeholder
capacities on its own entry (the axis `autosize` flag names the deferral).
When only head capacities are pending, explicit outdoor stage
capacities remain populated and `autosize = True` records the head work.
After `build()` the pending capacities are filled. The frozen blueprint keeps
the pre-build summary, and the built dwelling reports the post-autosize
summary.

### Zone-scoped controls

The composite accepts four zone-scoped control signals addressing one head
zone by its 1-based zone id (`ZoneInfoDict["id"]` in `Dwelling.zones`). An
end-use broadcast applies a zone-scoped signal only to the composite serving
that zone, not to other composites:

```python
from hares import ControlSignal, Mode

bedroom_id = next(zone["id"] for zone in dwelling.zones if zone["key"] == "bedroom")
dwelling.apply_control(
    "Multi Head Mini Split",
    ControlSignal.zone_thermal_setpoint(
        bedroom_id, heat_c=18.0, cool_c=24.0, deadband_c=1.5
    ),
)
dwelling.apply_control(
    "Multi Head Mini Split",
    ControlSignal.zone_thermal_setpoint_delta(
        bedroom_id, heating_delta_c=-1.0, cooling_delta_c=-1.0
    ),
)
dwelling.apply_control(
    "Multi Head Mini Split",
    ControlSignal.zone_mode_override(bedroom_id, Mode.Off),
)
dwelling.apply_control(
    "Multi Head Mini Split",
    ControlSignal.zone_mode_override(bedroom_id, None),  # release the head override
)
dwelling.apply_control(
    "Multi Head Mini Split",
    ControlSignal.ideal_capacity_for_zone(bedroom_id, 1500.0, degraded=False),
)
```

`Signal` mirrors each constructor as `Signal.ideal_capacity_for_zone`,
`Signal.zone_thermal_setpoint`, `Signal.zone_thermal_setpoint_delta`, and
`Signal.zone_mode_override`, with nested pattern-matchable variants
`Signal.IdealCapacityForZone`, `Signal.ZoneThermalSetpoint`,
`Signal.ZoneThermalSetpointDelta`, and `Signal.ZoneModeOverride`.
`ControlSignal.from_dict` accepts the same dict shapes `to_dict` produces
(`type` is the variant name; `zone` is the zone id; setpoint keys are
`heating_setpoint_c`/`cooling_setpoint_c`/`deadband_c`, delta keys are
`heating_delta_c`/`cooling_delta_c`, and a missing `mode` releases the head).
The numeric zone-scoped constructors reject non-finite or out-of-range
values with `ValueError`. Ideal capacity is signed: positive watts request
heating, negative watts request cooling, and zero requests no delivery.
Absolute setpoints follow the shared per-field
domains: `heating_setpoint_c` in `[-50, 100]` C and `cooling_setpoint_c` in
`[0, 60]` C; `deadband_c` must be finite and non-negative within the tank
ceiling (up to `44.4` C) at parse time, and a paired setpoint signal also
requires `cooling_setpoint_c - heating_setpoint_c >= deadband_c`. A cycling
HVAC device holds the applied deadband to `[0.1, 10.0]` C. The relative
deltas (`heating_delta_c`, `cooling_delta_c`) are bounded to `[-20, 20]` C;
`zone_mode_override` rejects an invalid mode at parse time.
Unscoped `IdealCapacity`, `ThermalSetpoint`, and `ThermalSetpointDelta` and
unknown zone ids fail closed on a multi-head composite; legacy equipment
fails the zone-scoped capability gate (`validate_control` returns `False` and
`apply_control` raises `ValueError`).

### Multi-head metrics and output

A multi-head composite is one metered equipment with two declared end uses:
the catalogue emits separate `HVAC Heating` and `HVAC Cooling` aggregate
columns, both `hvac_heating_cop` and `hvac_cooling_cop` are wired from the
matching channels, and the two channel powers sum to the equipment meter. For
each multi-head zone, `RunMetrics.zone_metrics` populates the five optional
fields `hvac_electric_kwh`, `hvac_heating_delivered_kwh`,
`hvac_cooling_delivered_kwh`, `unmet_heating_kwh`, and `unmet_cooling_kwh`
(`hvac_electric_kwh` includes the head's standby share); single-head and
legacy zones leave all five fields `None`. The per-zone columns
`"Multi-Head HVAC Electric Power - {label} (W)"`,
`"Multi-Head Unmet Heating - {label} (W)"`, and
`"Multi-Head Unmet Cooling - {label} (W)"` are defined when any roster
equipment is dual-mode and sit at minimum verbosity 9, so no report preset
includes them; request them explicitly with `Selection.named(...)` or
`Selection.pattern(...)`, or read the metrics fields.

## DER grid codes and live updates

`PV`, `Battery` (including a DC-coupled hybrid) and `EV` accept a
`der_1547` configuration dict at construction and through the dwelling's
override map. Exactly one of `category` (`"I"`, `"II"` or `"III"`) or
`grid_code` (a named profile such as `"ieee_1547_cat_ii"`, or `"custom"`)
must be set; `overrides` adjusts the profile's protection and
frequency-Watt parameters, and `volt_var` / `volt_watt` configure the
autonomous voltage response. IEEE 1547 categories and named IEEE profiles
supply Category B defaults with per-field overrides; `"custom"` requires
every curve coordinate and `open_loop_response_time_s` explicitly (no
implicit Category B defaults); and `"en_50549_1"`,
`"as_nzs_4777_2_2020_a2_region_a"` and `"iec_61727"` define no autonomous
voltage response and reject `volt_var` / `volt_watt`. The resolved
curves, storage defaults (`q_at_night` true for storage, false for PV),
signed storage Volt-Watt composition, the continuous apparent-power
circle and the inverter-priority modes are documented in
[equipment/pv.md](equipment/pv.md), [equipment/battery.md](equipment/battery.md),
[equipment/ev.md](equipment/ev.md), [equipment/control-system.md](equipment/control-system.md)
and [equipment/power-factor.md](equipment/power-factor.md).

`PV(..., inverter_capacity_va=...)` and
`Battery(..., inverter_capacity_va=...)` set the inverter apparent-power
rating; `EV` uses `charger_capacity_va` for the same rating. `EV` with a
`der_1547` profile requires a bidirectional export function
(`v2g_enabled` or `v2l_enabled`). HPXML has no V2G/V2L declaration and Python
`EV(...)` construction does not expose `v2g_enabled` or `v2l_enabled`, so
export capability must currently be enabled through the dwelling's config
override map:

```python
overrides = {
    "EV": {
        "v2g_enabled": True,
        "v2g_max_discharge_w": 5000.0,
        "charger_capacity_va": 6500.0,
        "der_1547": {"category": "III", "volt_var": {}, "volt_watt": {}},
    }
}
```

Use `"v2l_enabled": True` (with `"v2l_max_discharge_w"`) for a V2L-only setup:
V2G supports Volt-VAR and Volt-Watt, V2L-only supports Volt-VAR and rejects
Volt-Watt, and a unidirectional EV rejects `der_1547`.

Reactive authority ranks an explicit `ReactiveSetpoint` (or
`PowerSetpoint(..., reactive_power_var=...)`) over
`PowerFactorSetpoint` over the autonomous response. `ReactiveModeRelease`
(`ControlSignal.reactive_mode_release()`) releases the override and
returns to the autonomous response with a bumpless transfer;
`InverterPriorityMode` (`ControlSignal.inverter_priority_mode(...)`)
switches which component yields in the apparent-power circle. On the
`ActionPlan` RL path a `ReactiveSetpoint` layout accepts the optional
discrete `release` column (`0` commands the row's `var`, `1` releases):

```python
from hares import ControlSignal, InverterPriority

dw.apply_control("PV", ControlSignal.reactive_setpoint(var=1200.0))
dw.apply_control("PV", ControlSignal.reactive_mode_release())
dw.apply_control(
    "Battery", ControlSignal.inverter_priority_mode(InverterPriority.Var)
)
```

`Dwelling.update_der(name, **kwargs)` reconfigures a live DER atomically.
At least one of `inverter_capacity_va` (a finite, non-bool number at least the
active-power rating for PV/Battery and for EV while a grid-code layer remains;
removing an EV's layer may restore its lower legacy rating) or `der_1547` (a
settings dict, or `None` to remove a configured grid-code layer) must be
supplied, and it returns whether the update changed the equipment. Omitting `der_1547`
leaves the layer untouched, while `der_1547=None` removes it. The update
is validated in full before anything mutates: empty updates, unknown
keywords, non-finite or below-rating values, removing the layer of a
tripped inverter, non-DER equipment and `CustomEquipment` fail closed
without changing live state. A successful update preserves SOC, stored
energy, thermal state, degradation and the simulation clock, refreshes
`resolved_model()` immediately, and is preserved by checkpoints and
`SteppableFleet` snapshots:

```python
changed = dw.update_der(
    "PV",
    inverter_capacity_va=6000.0,
    der_1547={"category": "III", "volt_var": {"open_loop_response_time_s": 0.0}},
)
```

`Dwelling.resolved_model()` and `DwellingBlueprint.validate()` both
return the same resolved-model dict shape, including every equipment entry's
`inverter_capacity_va`, `der_1547`, and `hvac_controller` read-backs (see
[HVAC controller capabilities and demand response](#hvac-controller-capabilities-and-demand-response)
for `hvac_controller`). `inverter_capacity_va`
reports the live apparent-power rating in VA for `PV`, `Battery`, and `EV`
(including unidirectional EVs, which always report their live EVSE
`charger_capacity_va` and allow rating updates via `update_der`; it is not a
DER export-capability sentinel), and `None` for all other equipment.
`der_1547` is `None` whenever no grid-code layer is configured (including on a
unidirectional EV). The live grid-code read-back carries `grid_code`,
`technology` (`"non_synchronous"` or `"energy_storage"`), `inverter_priority`
and the resolved `volt_var` and `volt_watt` curves. The strict TypedDicts
`VoltVarSettings`, `VoltWattSettings`, `VoltVarCurveDict`, `VoltWattCurveDict`,
`ResolvedDer1547Dict`, `ResolvedHvacControllerDict`, `ResolvedParameterDict`,
and `ResolvedEquipmentDict` are exported from `hares`.

## HVAC controller capabilities and demand response

Each thermostat-owning HVAC unit carries persistent controller metadata:
a three-state smart or conventional connectivity, a three-state line-voltage
or low-voltage wiring declaration, and the configured switching band
`deadband_precision_c` (the thermostat's existing configured hysteresis, not
the active event band). The strict `ResolvedHvacControllerDict` reads back as
four always-present keys:

```python
controller: ResolvedHvacControllerDict = {
    "smart_thermostat": True,          # True smart, False conventional, None unspecified
    "line_voltage_controller": True,   # True line voltage, False low voltage, None unspecified
    "deadband_precision_c": 1.0,       # configured band [C], not the event band
    "remote_dr_addressable": True,     # True addressable, False not, None unspecified
}
```

`Dwelling.hvac_controller(name)` returns that dict for a thermostat-owning unit
and `None` for non-HVAC equipment; an unknown name raises
`HaresEquipmentError`. The same dict is carried by
`Dwelling.resolved_model()["equipment"][i]["hvac_controller"]` and
`DwellingBlueprint.validate()["equipment"][i]["hvac_controller"]`, all
serialized through one shared helper, with `None` on non-HVAC entries.
`ResolvedHvacControllerDict` is exported from `hares`.

HPXML 4.x `<HVACControl><ConnectedDevice>` supplies the initial metadata. A
missing `<ConnectedDevice>` resolves to all-unspecified metadata (legacy
behavior); `<IsConnected>false</IsConnected>` resolves to a conventional
thermostat, which is never remote DR addressable; `<IsConnected>true</IsConnected>`
resolves to a smart thermostat whose `remote_dr_addressable` comes from
`<DemandResponseCapability>` (`true` addressable, `false` not addressable,
absent unspecified). A missing or non-boolean `<IsConnected>`, a non-boolean
`<DemandResponseCapability>`, and `IsConnected=false` with
`DemandResponseCapability=true` fail closed as parse errors. `<ControlType>`
and `<CommunicationProtocol>` are ignored, and line voltage is never inferred
from the equipment class or baseboard distribution.

Two keyword-only mutation methods update the live metadata atomically:

```python
dw.update_hvac_controller(
    "Gas Furnace",
    smart_thermostat=True,
    line_voltage_controller=True,
    deadband_precision_c=1.5,
    remote_dr_addressable=True,
)  # -> bool, True only when the controller actually changed

dw.update_all_hvac_controllers(line_voltage_controller=True)  # -> changed count
```

Omitted keywords leave that capability unchanged. For a multi-head composite,
`deadband_precision_c` reads back the first canonical head's configured band,
and naming a band applies it to every head after validating it against each
head's setpoint gap; a metadata-only update preserves heterogeneous per-head
bands. `update_hvac_controller(name, ...)`
targets only the single named equipment entry: paired heat-pump heating and
cooling entries (such as `"ASHP Heater"` and `"ASHP Cooler"`) are independent
entries, so update each name explicitly or use `update_all_hvac_controllers`
when both axes should change together. An empty update is
rejected; a valid update that already matches the controller returns `False`
or `0` without recording a replay blocker; an effective change refreshes the
affected `resolved_model()` entries and records the equipment-changed replay
blocker. `update_all_hvac_controllers` prepares every thermostat-owning unit
read-only before mutating any, so one target's rejection leaves the whole
roster untouched. `deadband_precision_c` rejects Python `bool` with `TypeError`
(and non-numeric values likewise); the boolean keywords accept only actual
`bool` values and raise `TypeError` for ints or strings. Rejected transitions
raise the engine error mapping (`HaresSimulationError` for an empty update, a
contradictory `smart_thermostat=False` with `remote_dr_addressable=True`, a
non-HVAC target, non-finite/negative band, a band violating the current
setpoint gap, or an `Addressable` declaration on a unit without
demand-response capability such as `IdealHvac`;
`HaresConfigError` for a band outside the thermostat class range;
`HaresEquipmentError` for an unknown equipment name). Declaring or preserving
`Addressable` requires `ControlCapabilities::DEMAND_RESPONSE`, and upgrading
`Conventional` to `Smart` without naming `remote_dr_addressable` yields
`Smart` with `NotAddressable` rather than enrolling the home silently. Live
controller mutation changes no solver state, RNG, clock, schedules, setpoints,
event band, timers or active demand-response state, and toggling smart or
wiring never changes the configured band.

Remote demand-response addressability gates only `ControlSignal.demand_response`.
Active curtailment is any demand-response signal resolving to a level other than
`DRLevel.Normal`: omitting `duration_s` (`duration_s=None`, the default) is an
indefinite active event and is gated on explicitly `NotAddressable` units. When
sent by name to an explicitly `NotAddressable` unit, active curtailment is
refused: `Dwelling.validate_control` returns `False` and `Dwelling.apply_control`
raises `ValueError`. On equipment that otherwise supports the signal, only
`DRLevel.Normal` or a zero duration (`duration_s=0.0`) passes the addressability
gate as a release, while negative durations still fail numeric validation.
Legacy units with `remote_dr_addressable=None` continue to accept demand
response. A statically supported, numerically valid broadcast queued with
`Dwelling.queue_end_use_control(end_use, signal)` treats each matched explicitly
not-addressable HVAC unit as expected non-delivery: it skips the unit without a
warning, without incrementing `RunHealth.rejected_control_signals`, and without
blocking a later lower-priority local control; the number of matched units
skipped in the step is exposed as `Telemetry.dr_non_addressable_signals`.
`Telemetry.equipment()` returns a strict `TelemetryEquipmentDict` whose
`remote_dr_addressable` list aligns with `names`: `1.0` for an addressable
controller, `0.0` for an explicitly not-addressable one, and `NaN` for
unspecified HVAC and all non-HVAC equipment. The matching observation
channels are `dr_non_addressable_signals` (unit `count`) and
`remote_dr_addressable[Name]` (unit `bool`), with live `ObservationPlan`
reads matching the telemetry snapshot bit-for-bit. `dr_non_addressable_signals`
resets on each step, on assembly and on checkpoint restore.

Mutated controller metadata persists across `save_state`/`load_state` and
full `save_checkpoint`/`restore_state` round trips, and a fully restored
dwelling resumes the same trajectory as the continuous run.
`restore_building_state` is deliberately different: it keeps the current
equipment roster and its controller metadata instead of restoring equipment
blobs, reinstalls the target's declared ventilation roster (rated flows, not
last-step dynamics), resets the building shell state, and clears the transient
non-addressable count. The per-equipment HVAC checkpoint versions persist the
controller and band fields, including the multi-head composite's version 2 blob
(carrying its controller metadata and every head's configured switching band);
the current global `CHECKPOINT_VERSION` is `45`.

```python
dw.queue_end_use_control(
    EndUse.HVAC_HEATING,
    ControlSignal.demand_response(DRLevel.High, duration_s=3600.0),
)
dw.step()
print(dw.telemetry().dr_non_addressable_signals)
print(dw.telemetry().equipment()["remote_dr_addressable"])
```

## Live duct sealing

Ducted HVAC units (furnaces, central air conditioners, and heat-pump heaters
and coolers) expose their live duct distribution and accept mid-simulation
duct-sealing updates without replacing equipment. `Dwelling.duct_distribution(name)`
returns a `DuctDistributionDict` for an HVAC unit with a duct distribution and
`None` for equipment without one; an unknown name raises `HaresEquipmentError`:

```python
distribution: DuctDistributionDict | None = dw.duct_distribution("Gas Furnace")
assert distribution is not None
distribution = {
    "mode": "static",                   # "static", "dynamic", or "legacy"
    "effective_duct_dse": 0.8,
    "served_fraction": 0.8,
    "duct_loss_fraction": 0.0,
    "supply_leakage_frac": 0.04,
    "return_leakage_frac": 0.02,
    "supply_r_m2_k_w": 1.0,
    "return_r_m2_k_w": 1.0,
    "supply_ua_w_k": 20.0,
    "return_ua_w_k": 10.0,
    "fallback_served_fraction": None,   # dynamic ASHRAE 152 fallback, None when unrepresentable
}
```

`DuctDistributionDict` and `DuctDistributionModeName` are exported from
`hares`. `update_duct_sealing(name, ...)` updates one unit's live duct
configuration atomically and returns its effective distribution system
efficiency verbatim: the static split's `served_fraction` for direct-DSE and
static ASHRAE 152 units, `1.0` for a live dynamic-duct unit, and the legacy
effective DSE for a legacy unit. `seal_all_ducts(...)` applies the same update
to every ducted HVAC unit atomically and returns how many changed:

```python
dse: float = dw.update_duct_sealing(
    "Gas Furnace",
    supply_leakage_frac=0.04,
    return_leakage_frac=0.02,
    supply_r_m2_k_w=3.0,
    return_r_m2_k_w=3.0,
    dse=0.85,
)
changed: int = dw.seal_all_ducts(dse=0.85)
```

Omitted keywords leave the corresponding field unchanged; an empty update, a
non-finite or out-of-range value (leakage outside `[0, 1)`, R-value `<= 0`,
`dse` outside `(0, 1]`), an unknown name, or a non-ducted or non-HVAC target
raises `HaresEquipmentError` without mutating the dwelling. Numeric keywords
reject Python `bool` with `TypeError`. A valid update that changes nothing
returns the current DSE or `0` without recording a replay blocker; an
effective change records the equipment-changed replay blocker. On any unit
carrying a retained duct conductance, including a latent-dynamic unit still on
the static tier, an R-value update recomputes the matching conductance UA from
the updated insulation, independently of whether leakage activation arrives in
the same or a later update. Sealing or unsealing
extends the live thermal and humidity port layout monotonically when a
dynamic model or duct-loss share declares new zones, and a checkpoint restore
rebuilds those ports so the restored dwelling resumes bit-identically.

## Natural ventilation

Operable windows carry a validated control policy: the frozen
`NaturalVentilationConfig`, accepted as the keyword-only
`natural_ventilation=` argument on `Dwelling.from_hpxml` and
`DwellingBlueprint.from_hpxml`, or set on a builder with
`DwellingBlueprint.set_natural_ventilation(config)` (pass `None` to
clear). Supplying both the keyword and an
`overrides["natural_ventilation"]` entry fails with `ValueError`.

There are four modes. `automatic_comfort` (the default) opens the
windows only while the zone is warmer than both the outdoors and
`t_base_c` (default `22.778` °C), applies the outdoors humidity gate
(default `0.0115` kg/kg, clear with an explicit `None`), optional
`min_outdoor_temp_c` / `max_outdoor_temp_c` cutoffs, and a `max_ach`
cap (default `20.0`). `scheduled` rides a stateless schedule dict and
bypasses the comfort gate; its outdoor cutoffs default off and can be
configured explicitly. `forced_open` opens to
`open_fraction` (default `0.20`) with no schedule. `no_vent` disables
natural ventilation outright. Every mode takes `close_on_hvac`
(default `True`: the windows close while an indoor space-conditioning
unit is calling or will deliver; set `False` to allow simultaneous
open-window ventilation) and honors `UnavailablePeriod` availability.
With neither the keyword nor a reserved override, a dwelling with
operable windows assembles the `automatic_comfort` policy; a dwelling
without operable windows reports `None`.

```python
from datetime import timedelta
from hares import Dwelling, DwellingBlueprint, NaturalVentilationConfig, SimulationConfig

config = SimulationConfig(start_time="2023-06-01", duration=timedelta(days=1))

# Night-flush scheduled ventilation, allowed to run beside HVAC delivery.
night_flush = NaturalVentilationConfig(
    mode="scheduled",
    schedule={
        "kind": "daily_profile",
        "weekday": [0.0] * 8 + [1.0] * 8 + [0.0] * 8,
        "weekend": [0.0] * 8 + [1.0] * 8 + [0.0] * 8,
    },
    close_on_hvac=False,
)
dw = Dwelling.from_hpxml(
    "building.xml",
    None,
    "weather.epw",
    config=config,
    natural_ventilation=night_flush,
)

# Or on a blueprint, before the freeze:
blueprint = DwellingBlueprint.from_hpxml(
    "building.xml", None, "weather.epw", config=config
)
blueprint.set_natural_ventilation(
    NaturalVentilationConfig(mode="forced_open", open_fraction=1.0)
)
dw = blueprint.build()
```

The resolved policy reads back from the built dwelling:
`resolved_model()["natural_ventilation"]` reports `mode`,
`open_fraction`, `close_on_hvac`, `t_base_c` (set only in
`automatic_comfort`), `min_outdoor_temp_c`, `max_outdoor_temp_c`,
`max_outdoor_humidity_ratio`, `max_ach`, `schedule_kind`, the terrain
class, and the per-aperture AFN geometry (`openings`, where each opening's
`height_source` is `"overhang"`, `"configured"`, or `"default"`). `schedule_kind`
names the resolved schedule in its label spelling (`"daily profile"`,
`"column reference"`, `"solar aware"`, `"time windows"`, or `None`
when the policy reads no schedule); the schedule you *supply* is one
of the tagged `NaturalVentilationSchedule` dicts, whose `kind` spells
the same four snake_case (`daily_profile`, `column_ref`,
`solar_aware`, `time_windows`). A constant opening fraction is
`forced_open` with its `open_fraction`, not a constant schedule, and a
`kind = "constant"` dict is refused with that guidance.

At runtime, `Dwelling.natural_ventilation_open_fraction_override` reads and
`Dwelling.set_natural_ventilation_open_fraction_override(fraction)` sets (or
clears, with `None`) an operable-window opening-fraction override. A value
must be finite and in `[0.0, 1.0]` (`-0.0` canonicalizes to `+0.0`); a refusal
raises `ValueError` and leaves the previous override unchanged. While set,
`Some(f)` replaces the policy's configured fraction and skips schedule
evaluation while `no_vent`, `UnavailablePeriod`, the outdoor cutoffs, the
`automatic_comfort` temperature gate and adjustment, the HVAC interlock
(`close_on_hvac`), and `max_ach` remain authoritative; `None` restores the
configured arithmetic exactly. The override survives checkpoints and
`SteppableFleet` snapshots.

## Runtime multipliers

The runtime multiplier controls are persistent latched state that starts at
`1.0` (`None` for the operable-window override), survives steps and checkpoints,
and returns to neutral on a full rebuild (`reset_with_seed` or fresh
construction):

- `ControlSignal.usage_multiplier(multiplier)` (and the matching
  `DispatchRequest.usage_multiplier` / `Signal.UsageMultiplier` shapes) accepts
  a finite factor `>= 0.0`, canonicalizes `-0.0` to `+0.0`, and accepts factors
  above `1.0`. It scales scheduled loads, event-driven and wet appliances, and
  all five water heater models. The multiplier is applied once at the load that
  draws the power or water: `load_fraction` remains orthogonal on load power and
  heating duty, absolute power setpoints are unscaled, and an explicit `1.0`
  is an exact pass-through. Sending `1.0` releases the override.
- `Dwelling.occupancy_multiplier` reads and
  `Dwelling.set_occupancy_multiplier(multiplier)` sets the occupancy factor
  (finite and `>= 0.0`, `-0.0` canonicalized to `+0.0`, `ValueError` on a
  refusal leaving the previous value untouched). It scales the scheduled
  occupant count that drives occupancy gains, `Telemetry.occupants_present` and
  the `OccupantsPresent` observation from one shared product.
- `Dwelling.natural_ventilation_open_fraction_override` and its setter layer
  the operable-window override described under "Natural ventilation".

`ActionPlan` compiles five reserved `@`-prefixed action targets beside the
named equipment targets, validated in Phase 1 before any dwelling mutates:

| Target | Signal type | Fields | Bounds |
|--------|-------------|--------|--------|
| `@plug_loads` | `UsageMultiplier` | `multiplier`, `usage_multiplier` | non-negative, finite |
| `@appliances` | `UsageMultiplier` | `multiplier`, `usage_multiplier` | non-negative, finite |
| `@water_heaters` | `UsageMultiplier` | `multiplier`, `usage_multiplier` | non-negative, finite |
| `@occupancy` | `OccupancyMultiplier` | `occupancy_multiplier`, `multiplier` | non-negative, finite |
| `@natural_ventilation` | `NaturalVentilationOpenFraction` | `open_fraction`, `natural_ventilation_open_fraction` | `[lo, hi]` in `[0, 1]`, or release-enabled `lo == -1.0`, `0.0 <= hi <= 1.0` |

`ActionPlan.NAT_VENT_RELEASE` is `-1.0`. On a release-enabled column the exact
`-1.0` decodes to `None` (release) before clamping, every other negative value
fails closed with `ValueError`, and nonnegative values clamp to `Some(f)` in
`[0, hi]`. `@plug_loads` expands to scheduled plug loads, `@appliances` to
event-driven and wet appliances plus scheduled refrigeration, cooking, laundry
and dishwasher loads, and `@water_heaters` to every water heater model
including `IndirectTank`; `ProtocolBridge` belongs to no group and an empty
group is an explicit no-op. Equipment-group expansion is the engine's typed
`Equipment::usage_group` classification, capability-checked for every matched
unit before any mutation. `SteppableFleet.step_into_buffers` caches the resolved membership in its batch
scratch per `(action_plan_id, dwelling_id, roster_epoch)` (alongside the
scratch's fleet key) for zero steady-state engine allocations;
`batch_step_with_plan` (and `VecDwellingGymEnv` on its compiled path) reuses a
per-dwelling `ActionTargetCache` keyed on the same `(action_plan_id,
dwelling_id, roster_epoch)` across Phase 1 validation, Phase 2 apply, and
successive steps so steady-state reserved-group dispatch allocates nothing for
target expansion. Legacy `batch_step` expands each reserved group once in
Phase 1 and reuses that expansion in Phase 2, and `DwellingGymEnv` /
pure-Python fallback paths resolve membership through
`Dwelling.usage_group_targets(target)`. `Dwelling.usage_group_targets(target)`
reads the sorted roster names an equipment-group target addresses on the live
dwelling (an absent group returns an empty list; a non-group target raises
`ValueError`). The same Phase-1 validation and Phase-2 apply semantics serve
`batch_step`, `batch_step_with_plan`, `SteppableFleet.step_into_buffers`, and
both Gym environments. Unknown `@` targets, mismatched signal types, and
fields outside a reserved target's vocabulary fail closed at compile time.

## Python-implemented equipment

`hares.CustomEquipment` is a subclassable base class for a physical
model written in Python. A subclass overrides `descriptor()` and
`step(env, dt_s, ports)` and may override the optional hooks below. The
model is backed by the engine's own `Equipment` implementation, so it
participates in every surface a built-in unit does: warm-up, control
dispatch, telemetry recording, checkpointing and RL batch stepping.

```python
from hares import (
    ControlCapabilities,
    CoreCapabilities,
    CoreOutput,
    CustomEquipment,
    EndUse,
    EquipmentDescriptor,
    FuelType,
    Mode,
    PortDeclaration,
    Signal,
    TelemetryField,
    ThermalCategory,
)


class HeatPump(CustomEquipment):
    def __init__(self, rated_w: float = 3000.0):
        super().__init__()
        self.rated_w = rated_w
        self.setpoint_w = 0.0

    def descriptor(self) -> EquipmentDescriptor:
        return EquipmentDescriptor(
            name="PyHeatPump",
            end_use=EndUse.HVAC_HEATING,
            equipment_type="PyHeatPump",
            fuel_type=FuelType.Electric,
            core_capabilities=(
                CoreCapabilities.ELECTRIC
                | CoreCapabilities.HAS_MODE
                | CoreCapabilities.THERMAL
            ),
            control_capabilities=ControlCapabilities.POWER_SETPOINT,
            telemetry_fields=[TelemetryField("power", "kW", "power")],
        )

    def ports(self):
        return [PortDeclaration.electrical(), PortDeclaration.thermal(1)]

    def init(self, context):
        # The final identity is assigned before init runs.
        assert context.equipment_id != 0
        return CoreOutput(
            electric_w=0.0,
            electric_convention="consumption",
            operating_mode=Mode.Off,
            thermal_output_w=0.0,
        )

    def validate_control(self, signal):
        match signal:
            case Signal.PowerSetpoint(active_power_w=watts) if watts < 0.0:
                raise ValueError("power setpoint must be non-negative")
            case Signal.PowerSetpoint():
                pass
            case _:
                raise ValueError("unsupported signal")

    def apply_control(self, signal):
        match signal:
            case Signal.PowerSetpoint(active_power_w=watts):
                self.setpoint_w = min(watts, self.rated_w)

    def step(self, env, dt_s, ports):
        ports.add_electrical(active_power_w=self.setpoint_w)
        ports.add_thermal(
            zone=1,
            sensible_w=self.setpoint_w,
            category=ThermalCategory.HvacHeating,
        )
        self.set_output("power", self.setpoint_w)
        mode = Mode.Heating if self.setpoint_w > 0.0 else Mode.Off
        return CoreOutput(
            electric_w=self.setpoint_w,
            electric_convention="consumption",
            operating_mode=mode,
            thermal_output_w=self.setpoint_w,
        )
```

### Registration

A custom equipment joins a dwelling one of two ways.

- `DwellingBlueprint.add_custom_equipment(factory)` registers a zero-argument
  callable that returns a fresh `CustomEquipment`. The factory is invoked at
  every assembly (`build()`, `validate()`, `catalogue()`, every
  `SimulationPlan` segment and `reset_with_seed()`), so each assembly gets
  its own instance and no mutable state is aliased between them. A
  non-callable is refused eagerly with `TypeError`.
- `Dwelling.add_custom_equipment(equipment)` registers a built instance
  directly, `Dwelling.add_equipment(equipment)` passes it through the live
  `EquipmentInput` dispatch, and
  `Dwelling.replace_equipment(name, equipment, *, transfer_state=False)`
  replaces an existing unit (including a custom one) by name. Every direct
  registration entrance assigns the final equipment id, injects the resolved
  electrical service and runs `init` before the roster commits, so a rejected
  candidate leaves the dwelling unchanged.

An instance is owned by exactly one dwelling: registering an already
attached instance fails with `ValueError`, and the instance is released when
its dwelling drops it, so a removed instance can be registered again.
Registration is rejected once recording has started (`ValueError`), because
the column set is frozen when the first row is recorded.
`DwellingBlueprint.equipment_names()` never invokes a registered factory.

### Environment and initialization views

The hooks receive frozen, typed views. `EnvironmentView` exposes `zones` (a
tuple of `ZoneView`), `zone(zone_id)` (raising `KeyError` for an unknown
zone), `weather`, `grid`, `electrical`, `price_signal`, `current_time` and
`time_res_s`; every sub-view is read-only and carries SI floats.
`EquipmentInitContext` carries the assigned `equipment_id`, `name`, `zone`,
`electrical_bus_id`, `zone_ids`, `nominal_voltage_v`,
`nominal_frequency_hz` and the optional `rng_seed`.

`init(context)` runs once at registration. It may return `None` only when an
empty `CoreOutput` already satisfies the declared `CoreCapabilities`;
otherwise it must return the initial output, which is validated against the
descriptor immediately. `step(env, dt_s, ports)` runs every timestep and
returns the step's `CoreOutput`.

### Ports and staged output

`ports()` declares the equipment's connections, and `step` writes through
the transactional `StepPorts` handle:

- `add_electrical(active_power_w, reactive_power_var=0.0, *, bus_id=0)`,
  `add_thermal(zone, *, sensible_w=0.0, radiant_w=0.0, latent_w=0.0,
  category=ThermalCategory.InternalGain)`, `add_shortwave(zone, shortwave_w)`,
  `add_humidity(zone, moisture_mass_flow_kg_s)` and
  `add_fuel(fuel_type, consumption_w)`.
- `bus_load_w`, `bus_generation_w`, `bus_net_active_w` and
  `bus_reactive_var` read the pre-step bus totals.

Every contribution is validated eagerly at the call site (for an exact
traceback) and committed only after the whole hook succeeded and the
`CoreOutput` and ports pass the engine's contract checks. An exception, a
contract violation or a panic leaves the engine's port slots and the
previously committed `CoreOutput`, telemetry and stored energy untouched,
and ends the run. Mutations the hook already made to its own Python
attributes are not rolled back. A handle leaked past `step` refuses further
writes with `RuntimeError`.

`set_output(name, value)` publishes one declared telemetry field for the
current hook, `clear_output(name)` withdraws a declared nullable field and
`set_stored_energy_j(joules)` stages the equipment's stored energy. An
unknown name raises `KeyError`; a non-finite value raises `ValueError`; and
clearing a non-nullable field raises `ValueError`. Every step must stage a
complete publication: an omitted nullable field is recorded as Arrow null
(no stale carry-forward) and an omitted non-nullable field fails closed.

### Control dispatch

A custom equipment declares the signals it accepts through
`control_capabilities`, and an `Actor` dispatches to it by name with a
`DispatchRequest` (for example
`DispatchRequest.power_setpoint(target="PyHeatPump", active_power_w=2000.0)`).
The engine's Rust capability check runs first; `validate_control(signal)` is
the read-only pre-flight hook and `apply_control(signal)` applies the
signal. Both receive an inspectable `hares.Signal` and can pattern-match it
(`case Signal.PowerSetpoint(active_power_w=watts):`). Declaring control
capabilities without overriding `apply_control` is refused with
`HaresEquipmentError`, and an unoverridden `prepare_control` is a no-op, so
a simple model is not called twice per step. As for built-in equipment,
`apply_control` must be overwrite-safe and idempotent: an immediate
`EvPlugIn` is applied eagerly and again when its queued request drains. A
Python exception raised in a control hook propagates immediately with its
type, arguments and full `__traceback__`.

### Electrical service validation

`Dwelling.set_electrical_service`, `Dwelling.upgrade_panel`, full dwelling
checkpoint restore (`load_state`), and fleet snapshot restore call the
optional read-only `validate_electrical_service(service)` hook on every
installed custom equipment before committing a live service mutation or a
restored state. The argument is the uniform
seven-key `ResolvedElectricalServiceDict` (`phase`, `line_to_neutral_v`,
`line_to_line_v`, `standard`, `busbar_rule`, `main_breaker_a`,
`busbar_rating_a`), the same shape
`resolved_model()["electrical_service"]` returns, never collapsed to a
preset string. Raise an exception to refuse the candidate: the original
exception type, arguments and traceback propagate to the caller and the
dwelling, equipment state, warning log and replay state are left
untouched. The hook is read-only and has no commit counterpart; an
unoverridden hook is skipped entirely and accepts every service. Warnings
produced during restore validation are discarded because the checkpoint's
saved warning log is authoritative.

### Telemetry columns

Every field a custom equipment declares in `descriptor().telemetry_fields`
enters the output catalogue as `equipment:{name}:{field}` at
`min_verbosity = 0` (present at every verbosity), in declared order, with
the declared unit, kind, aggregation, sampling and nullable flags. A value
passed to `set_output` is in SI; the report writer applies the single
declared-unit conversion, so a field declared in `kW` records 1500 W as
`1.5`. The column's Arrow schema metadata carries `unit` and
`unit_source = "telemetry_field"`, and a named
`Selection.named(["equipment:PyHeatPump:power"])` report resolves the same
column. A duplicate or reserved column name fails closed at registration.

### Checkpointing

A custom equipment's state rides the dwelling checkpoint inside an opaque
envelope, without changing the global checkpoint version. `save_state()`
returns the model's bytes (the default returns `b""`), `load_state(state)`
restores them (the default accepts only `b""`), and `checkpoint_version()`
versions that payload (the default is `1`). The adapter validates the
envelope's magic, CRC, version and a deterministic descriptor fingerprint
before the subclass's `load_state` sees its bytes. A failed restore rolls
back the adapter's caches and the instance's built-in attribute containers;
internals of custom objects held in attributes and state stored only in
`__slots__` are outside that rollback boundary. `uses_rng_stream()` opts
into an assigned random stream, which `reseed(seed)` re-derives;
`reset_stochastic_state()` rewinds stochastic schedule state and runs during
warm-up. A `CustomEquipment` cannot be pickled, and neither can a dwelling
carrying one: rebuild and re-register instead.

A full dwelling checkpoint preserves the custom equipment's Python state and
adapter caches. `SimulationPlan` has different semantics: every segment
assembles fresh equipment from its blueprint and transfers only the building
state, so custom equipment starts each segment with a fresh instance rather
than resuming the previous segment's equipment checkpoint.

### Version 1 boundaries

Version 1 fails closed on surfaces without a blueprint allocation path:
fluid and custom-domain ports fail at declaration or registration,
island-forming sources, integrated DC PV, autosizing and ZIP models remain
unsupported via their fail-closed defaults, and coordinated site export/PV
allowances are enforced during the step invariant pass when a dwelling's
site export limit is exceeded. `Fleet` and `SteppableFleet` are excluded
because they are constructed from serializable configuration without
Python-object channels. `Dwelling`, `DwellingBlueprint`, `SimulationPlan`
and `VecDwellingGymEnv` (both the native batch paths and the pure-Python
fallback) are fully supported.

### RL batch isolation

When one environment in a `VecDwellingGymEnv` batch carrying a custom
equipment fails during a step, only that row ends: it reports
`terminated=True`, `info["error"] == True`, `info["error_msg"]`, and
`info["step_exception"]` holding the exact original Python exception object
with its `__traceback__`. Sibling environments step on unaffected, across
the native `batch_step`, the planned `batch_step_with_plan` and the
pure-Python fallback paths.

## EV driver mode

`EV` takes a keyword-only `driver_mode` and reports the configured value
back as the `EV.driver_mode` property (`None` when omitted). The value is an
`EvDriverMode` (`Auto` or `Manual`, with `EvDriverMode.auto()` /
`EvDriverMode.manual()` and the case-insensitive
`EvDriverMode.from_str("auto")` / `EvDriverMode.from_str("manual")`).

`Auto` (the default, and what an omitted or `None` `driver_mode` resolves
to) attaches the built-in `EvDriver:<name>` actor to the EV when it joins a
dwelling, so the vehicle-use simulation owns its charging. `Manual` leaves
the EV actorless: `Dwelling.add_ev(ev)` registers no driver, and every
`ControlSignal` the EV accepts (`PowerSetpoint`, `SOCTarget`, `EvPlugIn`,
`EvDrive`, `EvAwayCharge`) is yours to write. Use
`Dwelling.add_ev_with_driver(vehicle_id, archetype_id, seed)` to attach an
archetype driver explicitly (replacing the default built-in driver), or
`Dwelling.add_actor_by_name` to pair a
`Manual` EV with your own actor. The ownership contract, the idle
`ControlSignal.power_setpoint(active_power_w=0.0)` behavior and the
`EvPlugIn` / `EvDrive` / `EvAwayCharge` controls are described in
[equipment/ev.md](equipment/ev.md).

## Reinforcement learning

The `hares.rl` package wraps the engine in Gymnasium environments
(`DwellingGymEnv` for one dwelling, `VecDwellingGymEnv` for a fleet stepped
through the extension's batch entrypoints: the precompiled
`batch_step_with_plan` action-plan path when its preconditions hold, legacy
`batch_step` outside them; the vector class is a
`gymnasium.vector.VectorEnv`, the per-env spaces on
`single_observation_space`/`single_action_space`, so the standard vector
wrappers compose). Both environments compile an `ActionPlan` at construction,
so scalar and vector constructors reject identical static layout and bounds
faults up front, and both delegate their field bounds, schema inference,
discrete validation, and signal building to the engine. Both paths clip each
continuous action value to the declared bounds of its column before the value
reaches the dwelling, and the clipped values are counted on the acting
dwelling's run health in every build; the count is exposed with the run's
`RunResult`, alongside the other run-total counters. On every path, a discrete
action column (`mode`, `level`, `duration_s_present`, `release`) is validated
as an exact integer within its declared bounds and is never clipped; an
invalid value is refused before any dwelling steps. Action columns may target
equipment names or the five reserved `@`-prefixed targets through the same
action-field vocabulary as `ActionPlan`: `multiplier` / `usage_multiplier`
(usage multiplier), `occupancy_multiplier` (occupancy multiplier), and
`open_fraction` / `natural_ventilation_open_fraction` (operable-window
override). `hares.rl.gym_env.field_bounds` and
`hares._hares.field_bounds_table` expose the engine's single canonical
action-field bounds table (`action_field_bounds_entries` in
`hares-core::action_plan`): heating setpoints `[-50, 80]`, cooling setpoints
`[0, 60]`, `active_power_w` and `reactive_power_var` `[-1.0e6, 1.0e6]`,
`max_power_w`, `ramp_rate_w_per_s`, `period_s`, `multiplier`,
`usage_multiplier`, and `occupancy_multiplier` `[0.0, 1.0e6]`, unit-interval
fields `[0.0, 1.0]`, and the discrete vocabularies `mode` `[-1, 12]`,
`level` `[0, 4]`, and `duration_s_present` / `release` `{0, 1}`. The Gym action
space gives `@natural_ventilation` the release-enabled `[-1.0, 1.0]` interval
so `ActionPlan.NAT_VENT_RELEASE` is an accepted action, rejects any other
negative value before clamping, and uses the non-negative multiplier bounds
for the multiplier fields.

The layout schema is strict and fails closed across all fifteen signal kinds:
`ActionPlan` and the Gym layout constructors require every signal's required
field (`active_power_w` for `PowerSetpoint`, `var` or `reactive_power_var` for
`ReactiveSetpoint`, `target_soc` or `soc` for `SOCTarget`, and so on), reject
every unknown field uniformly, reject two aliases resolving to the same
canonical slot, infer `ReactiveSetpoint` for a `reactive_power_var`-only
layout rather than synthesizing a zero `PowerSetpoint`, reject
`active_power_w` combined with `var`, reject an incomplete `DemandResponse` or
a deadband without a setpoint, and hold custom bounds to the typed signal's
domain:
continuous endpoints must satisfy the field's `NumericDomain` (for example
cooling setpoints must lie inside `[0, 60]` and multipliers must be
non-negative), while discrete bounds must lie inside the canonical code range
and contain at least one valid integer code. A `deadband_c` column is
dynamically bounded by the target thermostat class of each dwelling.

The advertised `Box` is only a Cartesian outer envelope. The central
`Dwelling.check_control` numeric validation stays authoritative for the
cross-column ordering constraints after per-column clipping: `min_soc <
max_soc`, `min_soc < target_soc < max_soc` when both bounds are supplied,
`min_rh < target_rh < max_rh`, and `cooling_setpoint_c - heating_setpoint_c >=
deadband_c`. A tuple violating any ordering constraint is refused atomically
before stepping, clamp counting, replay recording, or equipment mutation on
every dispatch path: `DwellingGymEnv`, `VecDwellingGymEnv`'s pure-Python
fallback, legacy `batch_step`, and precompiled `batch_step_with_plan`. The
single-dwelling environment and every vector path (compiled fast path, legacy
batch step, and pure-Python fallback) expand equipment groups against the
live roster and apply the dwelling targets with the same atomic validation and
clamp counting as the compiled plan. The reward
contract is one default on both environments: `reward_fn=None` pays minus the
step's net electric power in **kW**, converted once from the step dict's
`net_electric_power_w` in **W** (a 1 kW step pays -1.0), and a custom
`reward_fn` reads the same context's watts and owns its own scale. An episode's
truncating step finalises the run
through `finish()`; the finished `RunResult` is the wrapper's `run_result`
(one dwelling) or `run_results` (the vector), and the underlying dwellings
are reachable (`env.dwelling`, `envs`), so `health()` reads at any step.

The reset contract: `reset(seed=...)` restores the warmed-up state and
reseeds the random streams, without rebuilding. The warmed-up state is the
one the environment's construction built (the converged initial condition
its construction seed produced, snapshotted at construction); `load_state`
restores it and `Dwelling.reseed(seed)` re-derives every random stream the
dwelling holds for the seed given, with each stream at its start, so
`reset(seed=...)` fixes the random streams of the episode that follows. No
dwelling is re-constructed and no warm-up runs again; the explicit full
rebuild remains `Dwelling.reset_with_seed(seed)`. The observations are read
through a frozen observation plan (`Dwelling.observation_plan(fields)`,
built once per episode at reset): every step fills the environment's own
buffer in place through its buffer protocol, and `step()` returns a copy of
that buffer by default; a `VecDwellingGymEnv` constructed with
`copy=False` returns the buffer itself, overwritten by the next `step()` or
`reset()`, for callers that consume each observation before stepping again.

Two contracts the batched step inherits from the engine. A step whose
observation read fails ends that environment with its error:
`terminated=True`, the error named in `info["error_msg"]`, and its row of
the buffer set to NaN. A failed row also carries the Python exception
under `info["step_exception"]`: the exact original exception object a
custom equipment raised (its `__traceback__` included), or the mapped
engine exception the single-dwelling path raises for a native failure,
while the sibling environments step on. And a Python actor's publication
made outside `decide()` lands at the next drain (the next `decide()`'s
return); one made after the last drain is dropped.

The episode's lifecycle surface on the dwelling: `snapshot_state()` returns
the episode's state as the checkpoint blob (the checkpoint's own versioned
form), and `restore_state(state, seed=None)` restores it, optionally
re-deriving every random stream for the seed after the restore (the gym
reset's two calls in one). The pickle protocol carries the same checkpoint
state in the binary form: a pickled dwelling carries its config (the inputs
and settings it rebuilds from) beside the binary checkpoint blob, and the
unpickled dwelling resumes the episode (its next step is the uninterrupted
run's next step, bitwise).
The pickle does not carry actors added to the dwelling after
construction: the unpickle refuses rather than resume without them. The gym
environments capture their initial episode snapshots in the binary checkpoint
format; `simulation_plan.py` and the HELICS federate's `save_checkpoint()`
keep the JSON default, and the HELICS restore path auto-detects a binary model
checkpoint if one is supplied.

`VecDwellingGymEnv` carries two episode-lifecycle additions. `reset(mask=...)`
resets only the masked envs (the default mask resets every env): an
unmasked env's state, clock and random streams are untouched, so its next
steps are bitwise the run's own. And with `auto_reset=True`, a step whose
env ended (terminated or truncated) resets that env alone before the step
returns: its observation is the new episode's first one, the ended
episode's last observation rides `info["final_observation"]`, and its
`info["seed"]` is the new episode's applied seed. Every step row carries
the env's current episode seed (omitted before that env's first reset),
the same field the single-dwelling environment reports. Each env's
episode seeds derive from the constructor's `seed_sequence` (a
`numpy.random.SeedSequence`): the sequence spawns one child per env and
each of the env's episodes draws its seed from its child's next spawn, so
the seeds are deterministic in (caller SeedSequence, env index, episode
count) and independent across envs; with no SeedSequence the seeds draw
from OS entropy, like `reset(seed=None)`. An explicit `reset(seed=int)`
keeps the documented `seed + env index` form; a numpy integer is that
same form, and any other seed type is refused naming the type before the
reset touches a dwelling.

The observation's schedule, occupancy and clock fields read the engine's
own state at the step: `schedule_row` (the environment's published
schedule row, NaN when the state carries none), `occupants_present` (the
schedule's occupancy column value times the resident count times the dwelling's
runtime `occupancy_multiplier`, i.e. `fraction * occupancy_scale *
occupancy_multiplier`, the product the occupancy gains read; 0.0 when the
dwelling carries no occupancy column, NaN before the first step where no
schedule row has been read yet), `clock_hour` (the step's own start instant's
fractional local
hour, in [0, 24), the same instant the step dict's `timestamp` carries),
`clock_day` (that instant's local date's day of year) and `clock_step`
(the dwelling's step index).

The plan also labels each field's unit through
`ObservationPlan.field_units` (the same unit vocabulary the output
catalogue uses; an actor telemetry channel carries the empty unit because
the engine does not know its unit), and its channel vocabulary covers
whole-home fuel power
(`gas_power_w`), the volume-weighted conditioned living-air temperature
(`conditioned_living_air_temp_c`), the non-air RC thermal mass nodes
(`mass_node_temp[<node_id>]`), the electric-resistance strip fraction
(`aux_strip_frac`), EV home-connection status and connected-only SOC
(`ev_connected` / `ev_connected[Name]` and `ev_connected_soc` /
`ev_connected_soc[Name]`), per-standard-end-use electric and fuel rollups
(`end_use_electric_w[<end_use>]` / `end_use_fuel_w[<end_use>]`), the
envelope heat-flow pathways (`heat_flow[<path>]`, one of
`window_conduction`, `window_solar`, `wall`, `floor`, `roof`,
`infiltration`, `ventilation`, `natural_ventilation`, `internal_gains`)
and the instantaneous panel headroom margins (`panel_headroom_w`,
`panel_headroom_va`).
The step- and port-derived channels (`gas_power_w`, `aux_strip_frac`,
`end_use_*`, `heat_flow[*]`) report NaN before the first step and after
any restore, until the next completed step. State-backed channels
(`zone_temp`, `conditioned_living_air_temp_c`, `mass_node_temp`,
`panel_headroom_w`, `panel_headroom_va`) stay valid after a restore to an
initialized step; the step-0 observation row is all NaN, including after
a restore to step 0.
`Telemetry.gas_power_w` exposes the same completed-step fuel power and
the same validity guard.

The extension's `batch_step` takes the actions as a C-contiguous
`(n_envs, n_actions)` float64 buffer (read in place, one row per dwelling;
a read-only buffer is accepted; `None` steps every dwelling with no
actions). The action and observation output buffers must not share bytes,
and no other thread may access the observation buffer or an alias until the
call returns. The entrypoint builds no step dicts unless asked:
`include_step_dict=True` adds each row's `"step"`, the same
dict `Dwelling.step()` returns, for the reward functions that read it.
Its `info` carries `"warning_count"` as an int on every step (the warnings
themselves under `"warnings"`, only when the count is non-zero), and a
failed step's fatal flag is the dwelling's own state, never its message's
wording.

The lower-level `ActionPlan` + `batch_step_with_plan` pair is the
precompiled action-plan path for the same contract: `ActionPlan(action_layout,
signal_type_by_equipment, action_bounds)` validates the layout once
(duplicate and case-variant duplicate fields, duplicate aliases of one
canonical slot, removed action keys, unknown signal types and unknown reserved
`@` targets, unknown fields on every signal kind, a `deadband_c` column with no
setpoint, a `release` column on any signal kind other than `ReactiveSetpoint`,
a missing required field for any of the fifteen signal kinds, a
`duration_s_present` without a `duration_s`, malformed bounds, continuous
bounds outside the field's numeric domain, and discrete or operable-window
bounds outside their canonical domains or containing no valid code) and
`ActionPlan.NAT_VENT_RELEASE` exposes the operable-window release sentinel.
`batch_step_with_plan(dwellings, actions, plans, plan, obs_out,
include_step_dict=False)` steps with two lock acquisitions per environment on
the Rayon pool and deterministic target order, reusing a per-dwelling
`ActionTargetCache` keyed by `(action_plan_id, dwelling_id, roster_epoch)`
across Phase 1, Phase 2, and successive steps so steady-state reserved-group
expansion allocates nothing. Precompiling eliminates
per-step Python action-layout and bounds marshaling and plan compilation,
reducing calling-thread allocations 2-3x on eligible batches, while total
wall-clock latency remains governed by Rayon step execution on small
single-column layouts. This precompiled action-plan path applies only to a
batch whose dwelling handles are unique, none of which configures
`health_policy.max_clamped_actions`, and where no other thread mutates a
dwelling or accesses the action buffer or an alias for the duration of the
call; both `batch_step` and `batch_step_with_plan` accept read-only action
buffers without copying and reject an action buffer whose bytes overlap
`obs_out` with `ValueError`.
Legacy `batch_step` remains the compatibility path outside the unique-handle,
health-policy, and dwelling-mutation preconditions; both paths require the
buffer exclusivity documented above. Legacy `batch_step` also
compiles its action layout through `ActionPlan` for deterministic sorted
target dispatch, so it rejects case-variant duplicate fields (for example
`heat_c` and `HEAT_C` on the same equipment) and validates malformed layouts
even when `actions=None`. `VecDwellingGymEnv` compiles its plan in the
constructor and dispatches every eligible step through `batch_step_with_plan`
automatically: unique dwelling handles, no configured `max_clamped_actions`,
and the module's `batch_step` entrypoint unmodified (with the action
attributes the plan was compiled from unreplaced).

Two resource contracts the batch paths own. `Fleet.simulate` runs its
homes on a process-wide pool cached per thread count: the first call
with a given `n_threads` builds the pool, every later call with the
same count reuses it, so an RL harness calling `simulate` per episode
pays the worker threads' spawn once, not per call (`n_threads=0` keeps
the global Rayon pool). Those cached pools and the global Rayon pool live
for the process lifetime; a `SteppableFleet`'s dedicated worker pool is
owned by the fleet and dropped with it. And the episode's reports are subject to the
`max_memory_rows` soft cap documented with the report destinations
below: a long training run whose memory
report would balloon past the cap is refused at the config with the
remediation named, never left growing unbounded in the background. The
RL-shaped fix is a callback destination or a streamed file, not a
bigger frame.

## Warm-up

Every dwelling warms up by default: the warm-up repeats the run's
first day until the EnergyPlus warm-up convergence criteria are met
(at most 25 days). When they are met, the recorded run starts from a
periodic initial state. If the cap is reached first, health records the
non-convergence and a warning: the default policy proceeds from the current
thermal state, while a policy requiring warm-up convergence fails the run.
Warm-up steps are never reported (the first report row is
`start_time`). The criteria are the EnergyPlus defaults: the daily
maximum and minimum zone air temperature against
`temperature_tolerance_c` (0.4 delta C) and the daily peak HVAC
heating and cooling delivered against `loads_tolerance` (0.04, with
the 100 W floor), for every zone, with at least `min_days` (1) and at
most `max_days` (25) warm-up days. The daily peak HVAC delivery is the
zone's total sensible delivery, convective plus long-wave radiant, so
a radiant HVAC class is not under-counted; see
`docs/PHYSICS_DECISIONS.md` for the EnergyPlus equivalent.

The `warmup` keyword on `SimulationConfig` has three cases: an omitted
keyword runs the convergence loop with the Rust defaults; an explicit `warmup=None`
disables the warm-up (the run starts from the construction's initial
state, the outcome reads `disabled`); a `WarmupConfig(...)` sets the
criteria. The outcome is read from `RunResult.health.warmup` (or
`dwelling.health().warmup` before the run): `days_run`, `converged`
and the last day's residuals. The residuals keep the worst-temperature
summary (`worst_zone`, `max_temperature_c`, `min_temperature_c`,
`heating_load`, `cooling_load` of the zone with the largest daily
maximum temperature residual) and carry `failing_zones`, a list of
`WarmupZoneResiduals` for every zone that failed a check on the final
warm-up day: each names its `zone`, its four residuals, and
`failed_checks`, a list of `WarmupCheck` values (`MaxTemperature`,
`MinTemperature`, `HeatingLoad`, `CoolingLoad`). A converged day's
`failing_zones` is empty, and the non-convergence warning names every
failing zone and its failed checks.

```python
from hares import Dwelling, SimulationConfig, WarmupConfig

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    defaults="path/to/HARES/defaults",
    config=SimulationConfig(
        start_time="2023-01-01T00:00:00-07:00",
        duration=2 * 86400,
        time_res=3600,
        warmup=WarmupConfig(max_days=2),
    ),
)
outcome = dw.health().warmup
print(outcome.outcome, outcome.days_run, outcome.converged)
```

## Results

One run carries one result: `Dwelling.simulate()` and
`Dwelling.finish()` return the run's `RunResult`: the reports' delivered
outputs, the metrics, the health totals, the warning record, the versioned
capability flags and model validity, and the provenance.

```python
from hares import Destination, Dwelling, ReportSpec, Selection, SimulationConfig

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    config=SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=86400,
        time_res=900,
        metrics=True,
        reports=[ReportSpec("frame", Selection.verbosity(2), Destination.memory())],
    ),
    defaults="path/to/HARES/defaults",
)
dw.initialize()

# Run the whole horizon: the return value is the run's RunResult.
result = dw.simulate()

frame = result.reports[0].table()   # the memory report's polars DataFrame
print(result.metrics.total_energy_kwh.net_energy_kwh)
print(result.health.clamped_actions)
for warning in result.warnings:
    print(warning.source, warning.message)
print(result.provenance.bldg_id, result.provenance.site_utc_offset_s)
print(result.capability_flags.hvac_load_to_setpoint)
print(result.model_validity.scope)
```

### Run model metadata: `capability_flags` and `model_validity`

Every `RunResult` carries two versioned, machine-readable records derived at
finalisation from the run's live resolved model and equipment roster (never
from build constants), so downstream analytics can tell which physics and
control corrections are active in a run without reading release notes. The
metadata contract version is `1` (`hares_core::MODEL_METADATA_VERSION` in
Rust; the `version` property of both records in Python), self-contained and
independent of the checkpoint, thermal-snapshot, envelope and crate versions.

`result.capability_flags` is a `CapabilityFlags` with one boolean per model
correction, its `version`, and these names on both sides of the API:

| Flag | Active when | Selecting configuration |
|---|---|---|
| `ground_coupling_iso13370_slab` | A slab boundary resolves through a corrected ground-coupling model: the 2D Kiva ground domain (`RValueSource::KivaSlab`) on the live HPXML path or the retained ISO 13370 reduced annual-harmonic zone-to-ground model (`RValueSource::SlabIso13370`). | The building has at least one `Slab` boundary resolving through either corrected ground path. |
| `ground_coupling_iso13370_foundation_wall` | A below-grade foundation wall resolves through a corrected ground-coupling model: the 2D Kiva ground domain (`RValueSource::KivaFoundationWall`) on the live HPXML path or the retained ISO 13370 steady-state and whole-basement periodic ground model (`RValueSource::FoundationWallIso13370`). | A `FoundationWall` boundary resolving through either corrected ground path. |
| `envelope_rc_split` | A resolved boundary layer splits into more than one diurnal RC sub-layer (`split_rc_layer_count > 1`). The rule applies to every two-faced material layer and every kept same-zone fin layer, whether material or precomputed; two-faced precomputed LUT layers retain their supplied discretization. | A resolved layer on one of those paths whose areal resistance and capacitance exceed one diurnal sub-layer. |
| `envelope_band_limited_ladder` | A two-faced material boundary layer resolves past the five-sub-node cap and condenses to the fitted five-node band-limited ladder (`resolves_to_band_limited_ladder`); same-zone fins and two-faced precomputed LUT layers never reduce. | A non-same-zone capacitive material layer whose diurnal sub-layer count exceeds five. |
| `hvac_load_to_setpoint` | At least one space-conditioning HVAC unit runs the solver-driven load-to-setpoint part-load control law. | The equipment roster: every real HVAC class at every resolution, sequential-allocation members, the generic `Ideal HVAC` unit when its active `ideal_capacity_mode` is `on` or `auto` at a step of at least 300 s or with four or more speeds, the generic `Other` placeholder only through its thermostat opt-in, and Rust custom heating/cooling equipment declaring the law through `Equipment::hvac_load_to_setpoint` (the trait default reports `false` for heating/cooling end uses without sampling per-step solver targets). |

The two ground-coupling flag names retain their historical ISO 13370 spelling;
on the live HPXML path slabs and below-grade foundation walls resolve through
the 2D Kiva ground domains (`KivaSlab` and `KivaFoundationWall`), while the
legacy ISO 13370 sources remain for retained analytical and programmatic
boundaries.

`result.model_validity` is a `ModelValidity` with its `version`, a `scope`
and `corrections`: one `ModelCorrectionValidity` per correction in
deterministic canonical order (`ground_coupling_iso13370_slab`,
`ground_coupling_iso13370_foundation_wall`, `envelope_rc_split`,
`envelope_band_limited_ladder`, `hvac_load_to_setpoint`). Each entry carries
the correction name and its `state`:

- `active`: the run's configuration takes the corrected model path.
- `inactive`: the correction's model surface is present in the run, but the
  configuration does not exercise the corrected path (for example a thin
  capacitive layer that resolves one sub-layer, an above-grade foundation
  wall without a corrected ground path, or an `Ideal HVAC` unit in `off` mode).
- `not_applicable`: the run has no model surface the correction covers (no
  slab, no foundation wall, no capacitive layer, or no space-conditioning
  HVAC unit).

`scope` is `full` when every applicable correction is `active`, `partial`
when at least one applicable correction is `inactive`, and `not_applicable`
when no correction applies to the run. The Rust records derive
`serde::Serialize` with the same field names and `snake_case` enum strings as
the Python read-back.

```python
flags = result.capability_flags
validity = result.model_validity
print(flags.version, validity.version)
print(flags.ground_coupling_iso13370_slab, flags.hvac_load_to_setpoint)
print(validity.scope)
for entry in validity.corrections:
    print(entry.correction, entry.state)
```

The lifecycle: `initialize()` is required once before the first `step()`
or `simulate()`, both of which raise `RuntimeError` without it, and
`reset_with_seed` clears it (a fresh `initialize()` re-snapshots). A run
steps to its end either through `simulate()` or one `step()` at a time,
then `finish()` finalises it: the billing close, the recorders' flush and
publish (the final partial batch included), the metrics, the health, the
warning record, the versioned capability flags and model validity, and the
provenance, in one path. `finish()` is idempotent
(every call after the first returns the first call's result) and a
`step()` past the finished run is a `RuntimeError`. A run that ended at an
error stays ended: a failed batch callback (at a step's flush or at the
close) or an equipment past its failure budget latches the run, and the
latched run's `finish()` raises the latched error, carrying the original
cause, instead of returning a result.

```python
from hares import Destination, Dwelling, ReportSpec, Selection, SimulationConfig

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    config=SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=86400,
        time_res=900,
        reports=[ReportSpec("frame", Selection.verbosity(2), Destination.memory())],
    ),
    defaults="path/to/HARES/defaults",
)
dw.initialize()
for _ in dw.timesteps():
    dw.step()
result = dw.finish()          # the same finalisation simulate() runs
print(result.reports[0].rows)
```

`health()` is live: readable at any step, needing no report.

```python
from hares import Dwelling, SimulationConfig

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    config=SimulationConfig(
        start_time="2019-01-01T00:00:00",
        duration=86400,
        time_res=900,
    ),
    defaults="path/to/HARES/defaults",
)
dw.initialize()
dw.step()
print(dw.health().rejected_control_signals)
print(dw.health().warmup.outcome)   # "disabled" or "ran"
```

Requesting reports: a run records nothing no report asks for. A report is
a name, a selection (`Selection.verbosity(n)`, `.named([...])`,
`.pattern(glob)`, `.diagnostics()`), a frequency (`Frequency.timestep()`)
and a destination (`Destination.memory()`, `.parquet(path, overwrite=False)`,
`.csv(path, overwrite=False)`). A `Memory` destination retains the run's
batches and its `ReportResult.table()` returns the frame; `arrow()`
exposes the same batches through the Arrow PyCapsule interface, the
buffers shared, so any Arrow consumer reads them zero-copy; a file
destination's result is the published path (its `table()` and `arrow()`
raise, naming the report and its destination); a run with no report
carries no metrics.

A `Memory` destination's retention is the run's own row stream: one row
per step at the `Timestep` frequency (a period frequency reduces that
stream, never multiplies it). `SimulationConfig(max_memory_rows=n)`
caps it: a memory report whose run projects more rows than the cap
fails validation, at the constructor and at every later mutation,
naming the report, the projection, the cap and the remediation (stream
the report to a file destination, attach a callback, or raise the
cap). The default `max_memory_rows=None` keeps every run's behavior
exactly as before the knob existed; the cap never clips data, it
refuses the run that would pay the retention.

Each column's Arrow type is the report's schema's type for that column,
with units and enum labels read from the catalogue (polars drops Arrow
field metadata, so the schema, `ReportResult`'s and the catalogue's, is
where a column's unit and labels live).

## Process memory diagnostics

`hares.process_memory_usage()` returns a read-only `ProcessMemory` with the
current resident set size (`rss_bytes`), the peak resident set size
(`peak_rss_bytes`), and the measurement `source`. On Linux both values come
from one read of `/proc/self/status` (`VmRSS` and `VmHWM`) with a checked
KiB-to-bytes conversion, and `source` is `"linux-proc-status"`. A missing,
malformed, or overflowing field is reported as `None` (never `0`), and a
read failure is reported as `None` with a warning; off Linux both fields are
`None` and `source` is `"unavailable"`. The Rust counterpart is
`hares_types::process_memory()`, which the profiling summary and benchmark
harnesses share.

The measurement is diagnostic only: it is evaluated on demand, never read in
step loops, never used for admission or memory-budget accounting, and never
a test threshold.

## Checkpoints and restore

`Dwelling.save_checkpoint()` returns the model's versioned checkpoint blob
(physics, equipment and actor state, reports and the model clock) and
`Dwelling.load_state(state)` restores it while keeping the restoring run's own
runtime sidecar inputs (grid overrides, stored price signal, queued controls
and interest history). The three checkpoint-returning methods
(`save_state`, `snapshot_state`, and `save_checkpoint`) are aliases accepting
the keyword-only `format="json"|"binary"` and default to `"json"`, preserving
the legacy JSON bytes. `format="binary"` emits the framed `HARESDC\0`
postcard format with a trailing CRC-32/ISCSI checksum; any other value
(including a non-string or `bool`) raises `ValueError` before the dwelling is
touched. `load_state`, `restore_state`, `restore_building_state`, and
`load_state_with_runtime` auto-detect JSON and binary checkpoints, and
`Dwelling.__reduce__` embeds the binary form while legacy JSON pickles still
restore. Process-level orchestrators
that must resume a run from bytes alone pair the checkpoint with the runtime
sidecar: `Dwelling.save_runtime_state()` returns versioned postcard bytes of
that sidecar and `Dwelling.load_state_with_runtime(state, runtime_state)`
atomically restores both. The HELICS dwelling federate's `save_checkpoint()` /
`restore_checkpoint()` use this pair inside a versioned envelope; the fleet
snapshot frame already carries each dwelling's runtime sidecar.

A full restore requires the same equipment roster, report/metrics layout, and
physics profile: the checkpoint's required top-level `physics_profile` is
checked before thermal validation or mutation, so a same-profile restore is
bitwise while a cross-profile restore raises `HaresSimulationError` naming the
building, both profiles, and the remediation without changing the target
(details under "Physics profiles"). Restored equipment may extend the live
thermal and humidity port layout to match its checkpointed declarations.
Reports must use memory destinations. The
prior-segment `restore_building_state` keeps live equipment state and resets
the clock to step 0 and is not a resume contract; on a started or finished
target it reinstalls the target's current declared ventilation roster (rated
flows and declared shared physics, including live equipment changes), not the
prior run's last-step dynamic flows. A checkpoint written after
a tick-driven or external-weather step records the committed historical tick
(`last_external_weather`, with authoritative optional fields such as
`dew_point_c`, under `CHECKPOINT_VERSION` 45) so restore rebuilds
`latest_env` bitwise; it is never reused as the next step's runtime input, and
an external-weather dwelling still requires a fresh tick for the next step.

## SteppableFleet

`SteppableFleet` steps a fleet of dwellings together one step at a time.
Every fleet is constructed from one physics profile: `from_configs` rejects
mixed-profile configs with `ValueError` naming both homes/profiles, while
`from_hpxml_batch` broadcasts its one shared config to every home
(a mixed-profile batch is therefore unrepresentable). `snapshot_state(indices=None)`
captures the selected dwellings as a `bytes` frame and
`restore_state(state, seed=None)` restores one; a snapshot from another
profile raises `ValueError` before mutation. A
capture with no `indices` frames the whole fleet, and restoring it rewinds
the fleet's clock to the snapshot's step; a capture of an explicit
`Sequence[int]` frames only those dwellings, and restoring it restores
them in place only at the step at which the subset was captured (a
different step is refused with `ValueError`), leaving every unselected
dwelling untouched. The indices are canonicalized into ascending order,
so an unsorted selection restores the same dwellings as its sorted form.

```python
from hares import ControlSignal, DwellingConfig, SimulationConfig, SteppableFleet

config = DwellingConfig(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400, time_res=900),
)
fleet = SteppableFleet.from_configs([config], n_threads=0)
fleet.set_grid_voltage_all(0.95)
fleet.apply_control(0, "Gas Furnace", ControlSignal.thermal_setpoint(heat_c=21.0))
for _ in range(4):
    fleet.step()
state = fleet.snapshot_state()        # the whole fleet's frame
for _ in range(4):
    fleet.step()                      # branch A: step forward
fleet.restore_state(state)            # back to the captured step
fleet.step()                          # resumes the captured trajectory bitwise
```

`SteppableFleet.from_hpxml_batch(hpxml_paths, weather_paths, *,
start_time=None, duration=None, dt_seconds=None, config=None,
enable_zip_voltage=True, n_threads=0, schedule_paths=None, defaults=None,
bldg_ids=None, overrides=None, memory_budget_bytes=None,
per_dwelling_bytes=None, fixed_reserve_bytes=0)` builds one fleet from a
batch of HPXML
documents instead of hand-built `DwellingConfig`s. `hpxml_paths` holds one
path or `ParsedHpxml` handle per home; `weather_paths` is one path,
`ParsedWeather` handle, or `ExternalWeatherConfig` broadcast over every home,
or one entry per home. External weather builds need disabled warm-up, so pass
`config=SimulationConfig(..., warmup=None)`;
`schedule_paths` is absent (a generated schedule), one path or
`ParsedSchedule` broadcast over every home, or one entry per home (where an
entry may be `None` for a generated schedule on that home);
`bldg_ids` defaults to each document's zero-based position and `overrides`
supplies each home's override dict (or `None` per home); `defaults` supplies
the defaults tree (the packaged tree when omitted) and `n_threads` sets the
dedicated worker pool's thread count (0 builds serially and steps on the
global Rayon pool). An already-parsed handle is used as parsed,
so the file it came from is not read again. Without `config`, both
`start_time` and `duration` are required and `dt_seconds` (default
`900.0`) sets the timestep as a finite, positive whole number of seconds;
a `config` supplies the whole span
verbatim and is mutually exclusive with those three keywords.
`enable_zip_voltage=True` (the default) runs the defaults tree's
voltage-dependent ZIP table, the conservation voltage reduction response;
`False` rewrites every defaults-carried primary equipment row to constant
active and reactive power (including custom rows, gas-furnace blower rows,
and gas-boiler pump rows), while hard-coded secondary motor rows
(`FAN_MOTOR_ZIP`/`LOOP_PUMP_ZIP` on electric HVAC, AC, and heat pumps) and
direct resistive deep-sag physics remain outside the defaults table. An
empty batch, a per-home
sequence length mismatch, an invalid simulation span, and a negative
`n_threads` raise `ValueError`; a home that fails to build stays in
`build_errors` while the other homes run.

`observation_plan(fields)` compiles a frozen `FleetObservationPlan` for the
fleet's roster: `n_dwellings`, `n_fields`, `fields` and `field_units`
describe the shared row layout, and every home writes the same row into a
caller-owned buffer. Each field must resolve on at least one home; a name
no home carries (a typo, unknown end use or heat-flow pathway) raises
`ValueError` naming it, and an actor telemetry channel must resolve on
every home. A mixed roster reads `0.0` for an absent power, flow or
end-use channel and `NaN` for an absent state channel (battery SoC, zone
temperature, EV connection, auxiliary strip) on the homes that lack it.
Plans carry the fleet's identity, so a plan offered to another fleet is
refused with `ValueError`, and a plan stays valid across `snapshot_state`
and `restore_state`.

`set_grid_voltages(voltages_pu)` applies one grid voltage per home from a
C-contiguous float64 buffer of shape `[n_dwellings]` (a read-only buffer
is accepted); every value is validated before any dwelling changes, so a
refused vector leaves the fleet untouched. `step(weather=None)` and
`step_into_buffers(outputs, *, actions=None, action_plan=None,
voltages_pu=None, weather=None)` accept the one-shot weather argument
documented above (a broadcast `WeatherTick`, per-premise ticks, or a
`WeatherBatch`); whole-fleet preflight validates every supplied tick and every
active external premise's exact UTC epoch before any premise or buffer
mutates. `step_into_buffers` steps the fleet once
and fills every `(FleetObservationPlan, buffer)` output pair from the same
post-step state: each output buffer is a writable C-contiguous aligned
float64 buffer of shape `[n_dwellings, plan.n_fields]` or flat
`[n_dwellings * plan.n_fields]`. `actions` and `action_plan` are supplied
together (an `ActionPlan` with the `[n_dwellings,
action_plan.n_actions]` or flat `[n_dwellings * action_plan.n_actions]` row
matrix; passing either alone raises `ValueError`), and `voltages_pu` is
the per-home voltage vector when the caller does not set it separately.
Read-only input buffers are accepted without copying. All supplied
buffers are validated before the
GIL is released or anything mutates: dtype, alignment when non-empty,
C-contiguity, shapes with checked multiplication, writable outputs,
`actions`/`action_plan` pairing, and pairwise byte-range non-overlap
across every input and output buffer (output-output and output-input
aliases are refused with `ValueError`). Action rows targeting missing
equipment, deadband-band violations, and fleets whose health policy sets
`max_clamped_actions` are likewise rejected atomically with `ValueError`.
The caller contract: no other
Python thread may access any supplied buffer or an alias until the call
returns. A healthy step returns `[]` with no per-home Python allocations;
a home whose step or observation fails has its row filled with `NaN` and
is reported as a `FleetStepError` dict (`dwelling_index`, `bldg_id`,
`error`, `skipped`, `observation_index`), while its siblings step
normally. A finished fleet raises `HaresSimulationError`; a poisoned
internal lock raises `RuntimeError`.

```python
import numpy as np

from hares import ActionPlan, FleetStepError, SteppableFleet

fleet = SteppableFleet.from_hpxml_batch(
    ["path/to/home_a.xml", "path/to/home_b.xml"],
    "path/to/weather.epw",
    schedule_paths="path/to/schedules.csv",
    start_time="2019-01-01T00:00:00",
    duration=3600,
    dt_seconds=900,
    enable_zip_voltage=True,
)
meter = fleet.observation_plan(
    ["total_power_w", "reactive_power_var", "gas_power_w", "clock_step"]
)
diagnostic = fleet.observation_plan(
    ["battery_soc", "zone_temp[Indoor]", "equipment_power[Gas Furnace]"]
)
meter_out = np.zeros((len(fleet), meter.n_fields), dtype=np.float64)
diagnostic_out = np.zeros((len(fleet), diagnostic.n_fields), dtype=np.float64)
voltages = np.array([0.97, 1.03], dtype=np.float64)
actions = np.array([[21.0], [20.0]], dtype=np.float64)
plan = ActionPlan(
    [("Gas Furnace", "heating_setpoint_c")],
    {"Gas Furnace": "ThermalSetpoint"},
    [(-50.0, 80.0)],
)
fleet.set_grid_voltages(voltages)
errors: list[FleetStepError] = fleet.step_into_buffers(
    [(meter, meter_out), (diagnostic, diagnostic_out)],
    actions=actions,
    action_plan=plan,
)
for error in errors:
    print(error["dwelling_index"], error["bldg_id"], error["error"])
```

The frame is the engine's own binary form: a `HARESFS` header at envelope
version 4, a per-dwelling directory, each dwelling's checkpoint beside
its runtime sidecar (grid voltage and frequency overrides, price signal,
queued controls, actor-interest history), and a trailing CRC-32/ISCSI.
The envelope version covers the pending dispatch queue's control-signal
vocabulary, so a frame from an earlier build is refused rather than misread.
The snapshot is a counterfactual twin: restore it
and the fleet resumes the captured trajectory bitwise, including a
control queued just before the capture and any override in effect, so a
caller can branch from a state and return to it exactly. An observation
plan compiled before a capture needs no recompilation after
`restore_state`: the fleet's identity is unchanged by restore, the
existing `FleetObservationPlan` keeps filling its buffers, and replaying
the same inputs from the restored state reproduces the subsequent buffer
outputs bitwise.

`seed` re-derives every restored dwelling's random streams for the seed
given, so restoring the same frame with the same seed resumes identical
trajectories and a distinct seed diverges where the dwelling has
stochastic streams. Validation and ordinary restore failures are atomic:
a malformed, corrupted or mismatched frame is rejected with the fleet
unchanged. A panic or a failed rollback instead poisons the fleet, after
which later mutating calls fail closed. As with single-dwelling
checkpoints, every configured report must use a memory destination;
file-backed and callback reports cannot be restored.

The exception contract, on every mutating method: a negative or
out-of-range index raises `IndexError`; an empty or duplicate selection, a
malformed frame, a frame that does not match this fleet, an invalid buffer,
voltage or action row, an unknown observation field, or a plan from another
fleet raises `ValueError`; a failed or corrupted dwelling, a fleet poisoned
by a failed restore, and a step past the configured end raise
`HaresSimulationError`; and a poisoned internal lock raises `RuntimeError`.
Per-home step and observation failures are returned in the step result
(`FleetStepEntry` for `step()`, `FleetStepError` for `step_into_buffers()`)
rather than raised.

### SteppableFleet memory budgets and accounted usage

Both resident constructors (`SteppableFleet.from_configs(configs,
n_threads=0, *, memory_budget_bytes=None, per_dwelling_bytes=None,
fixed_reserve_bytes=0)` and `SteppableFleet.from_hpxml_batch`) accept an
opt-in keyword-only memory budget. `memory_budget_bytes` is the accounted
ceiling, `per_dwelling_bytes` overrides the calibrated per-dwelling planning
charge, and `fixed_reserve_bytes` is explicit headroom excluded from
`accounted_bytes` (for process-global pools, build transients, and
caller-owned state). Passing `bool`, a non-integer, an overflowing integer, a
non-positive budget or charge, a negative reserve, or `per_dwelling_bytes` /
non-zero `fixed_reserve_bytes` without `memory_budget_bytes` raises
`ValueError` before any Rust construction work. Leaving every keyword at its
default keeps the unbudgeted behavior, build strategy, snapshot bytes, and
step semantics unchanged with no new admission or step-path accounting.

A resident fleet is never silently chunked. With a budget, pre-I/O admission
refuses an oversized roster after syntactic validation and before opening
inputs, parsing, or creating a dedicated worker pool. Prepared-input
constructors charge every resident prepared handle, pointer-deduplicated,
and reconcile handles retained by a supplied parse cache before the first
build, including failed preparations and the original HPXML handle retained
behind a zone-manifest overlay; later failed-wave cache reconciliation visits
each newly retained handle once. Budgeted construction builds in waves of
`max(1, n_threads)` homes and after each home recomputes the deduplicated
shared-input estimate (shared `Arc` owners counted once by pointer identity),
the full-run `Destination::Memory` recorder projection (the run's projected
rows plus one preallocated recorder chunk, times a conservative schema row
width), and the retained live-home charge. The first over-budget home in
input order drops every built dwelling and the dedicated pool and raises
`HaresSimulationError`; no partial fleet is returned. `HeterogeneousPhysicsProfiles`
and `AllSteppableDwellingsFailed` retain their existing precedence, and
requested homes later removed by the timing filter are still counted.

`SteppableFleet.memory_usage()` returns a read-only `FleetMemoryUsage`:
`homes`, `live_home_count`, `per_dwelling_charge_bytes`, `shared_input_bytes`,
`live_home_bytes`, `fold_bytes`, `result_bytes`, `checkpoint_bytes`,
`accounted_bytes`, `fixed_reserve_bytes`, `budget_bytes` (`None` when
unbudgeted), `has_unestimated_shared`, and `process_memory`. `accounted_bytes`
is the saturating sum of the five accounted components and excludes
`fixed_reserve_bytes`; every admission test checks `accounted_bytes +
fixed_reserve_bytes <= budget_bytes`. The per-dwelling charge and recorder
projection are conservative planning ceilings, not live RSS: `process_memory`
is a fresh diagnostic `ProcessMemory` read on demand and never participates in
admission, `/proc` is never read in budget checks or step loops, and a
fitting budgeted fleet is bitwise equal to its unbudgeted counterpart. An
unestimated shared owner (`has_unestimated_shared=True`) always refuses
budgeted admission as `SharedInputs` even with a non-zero fixed reserve;
unestimable `Destination::Memory` recorder growth refuses as `Results` reporting
the `max_memory_rows` cap and the Parquet/Csv streaming, callback, or
memory-budget-raising remediation.

`snapshot_state()` and `restore_state()` also respect the fleet's budget: a
configured budget admits the captured checkpoint entries and snapshot frame
transient (52-byte header, 24-byte directory entries, checkpoint payloads
with runtime sidecars, and restore staging) before encoding or decoding and
refuses over-budget operations with `HaresSimulationError` carrying the
structured refusal attributes, changing no dwelling state. Python's
`snapshot_state()` additionally charges one estimated copy of the encoded
frame for its `PyBytes` output (Rust callers pay no such copy). Budgeting
leaves the `HARESFS\0` encoding
unchanged: fitting budgeted and unbudgeted fleets have equal decoded
checkpoints and runtime sidecars and resume bitwise-equal trajectories.
Independently constructed frames need not be byte-identical because checkpoint
maps are unordered; repeated snapshots of one unchanged live fleet remain
byte-identical. A budget refusal
raises `HaresSimulationError` with `component` (`"shared_inputs"`,
`"live_homes"`, `"fold_cells"`, `"results"`, or `"checkpoint"`),
`budget_bytes`, `accounted_bytes`, `attempted_bytes` (the sentinel
`18446744073709551615` when unestimable shared inputs refuse),
`fixed_reserve_bytes`, `home_index`, `bldg_id`, and `homes_admitted`
attributes on both the fleet and steppable error mappers.

## Fleet

`Fleet` simulates building configs in streaming chunks and folds their reduced
period tables into a table-level [`FleetResult`](#results); the batch APIs below
are top-level fleet APIs, not `SteppableFleet` methods.

### Fleet memory budgets and accounted usage

`Fleet.simulate(report, *, n_threads=None, chunk_size=64,
raise_on_failure=None, progress=None, memory_budget_bytes=None,
per_dwelling_bytes=None, fixed_reserve_bytes=0)` accepts the same opt-in
keyword-only memory budget and validates every invalid argument class with
`ValueError` before any Rust work. The unbudgeted default keeps the existing
streaming behavior, validation order, result bits, and `NoCoveredWeight`
handling with no new refusal or accounting. With a budget, the effective
chunk size is clamped to `min(chunk_size, max_homes)`, where `max_homes` is
what the ceiling admits at the per-dwelling charge after the fixed reserve; a
ceiling admitting zero homes refuses before any home runs. Before each chunk
the run projects shared inputs plus the chunk's live-home charge plus retained
results and fold cells, attributing pre-chunk shared growth to `shared_inputs`,
sink/retained-result growth to `results`, and the live-home charge to
`live_homes`; after the chunk's outcomes exist it checks the shared inputs and
actual outcome tables and fields before folding; before every
`FleetFold` mutation it checks fold-cell growth, including mid-fold enum label
table and count-vector widening, as `component="fold_cells"`; and before the
final Arrow tables are built it checks their growth as `component="results"`.
Any refusal returns no `FleetResult`, emits one structured `tracing::warn!`
carrying the refusal fields, and raises `HaresSimulationError` with the same
structured attributes. Because the chunk size is clamped to the admitted home
count, streamed overshoot is bounded by one clamped chunk's build/outcome
transients plus the fixed reserve, never an unbounded run or an implicit spill;
a fitting budgeted run, including a chunk-clamped one, is bitwise equal to the
corresponding unbudgeted run.

`FleetResult.memory_usage` is a read-only property evaluated on demand (never
during step loops or budget checks): a finished result reports
`live_home_count = 0`, zero shared/live/fold/checkpoint bytes, the actual
retained `result_bytes` (the aggregate and covered-weight Arrow buffers plus
the retained `HomeResult` rows), `has_unestimated_shared = false`, the
configured `budget_bytes`, `fixed_reserve_bytes` and per-dwelling charge, and
a fresh diagnostic `process_memory` reading. On the Rust side the same surface
is `FleetSimulateOptions`, `Fleet::simulate_with_options`, and
`FleetResult::memory_usage()`.

On the Rust side, `FleetError` is now `#[non_exhaustive]` (alongside the new
`MemoryBudgetExceeded` variant); downstream exhaustive `match` expressions
over `FleetError` must carry a wildcard arm and will need review when a new
variant is added.

### Fleet shards, streaming sinks, and Arrow IPC fragments

`Fleet` can be partitioned into balanced contiguous shards and simulated into
a streaming result sink or a self-contained Arrow IPC fragment. On the Rust
side the surfaces are `FragmentPath`, `FleetShardSpec`, `FleetShardPlan::contiguous`
(with `home_count`, `shard_count`, `ranges` and `shard_of`), `Fleet::shard`,
`FleetHomeRecord`, `FleetResultSink`, `FleetRunSummary`,
`Fleet::simulate_to_sink` and `Fleet::simulate_to_fragment`.
`Fleet::simulate_to_sink` streams to a caller-supplied `FleetResultSink`;
`Fleet::simulate_to_fragment` is the built-in canonical Arrow IPC fragment
producer.
`Fleet::shard(spec)` validates the shard's range, clones only that slice of the
entries, preserves the declared alignment and progress callback, and clears the
full-fleet ResStock construction report rather than attributing it to the
shard. `FleetShardPlan::contiguous(home_count, shard_count)` rejects zero homes,
zero shards and more shards than homes; its first `home_count % shard_count`
ranges hold one extra home.

Python exposes `FleetShardPlan.contiguous(home_count, shard_count)` with the
read-only properties `home_count`, `shard_count` and `ranges`, plus
`shard_of(home_index)`; `FleetShardSpec` carries the read-only properties
`shard_index`, `shard_count` and `home_range`. `Fleet.shard(spec)` returns the
sliced fleet. `Fleet.simulate_to_fragment(report, directory, *, n_threads=None,
chunk_size=64, raise_on_failure=None, progress=None, shard_index=None,
shard_count=None, shard=None, home_index_offset=None, memory_budget_bytes=None,
per_dwelling_bytes=None, fixed_reserve_bytes=0)` returns a read-only
`FleetRunSummary` (`homes`, `coverage`, `n_succeeded`, `n_degraded`,
`n_failed`, `effective_chunk_size`, `peak_live_home_results`,
`memory_usage`). `shard_index` and `shard_count` must be supplied together and
slice the full fleet into that shard; `shard` runs directly on a pre-sliced
worker fleet. Supplying only one of `shard_index`/`shard_count`, combining
`shard` with them, or passing invalid shard arguments raises `ValueError`
before any Rust work. The fleet error mappers classify `NoCoveredWeightStream`
as `HaresSimulationError` with `ok`, `degraded` and `failed` attributes,
`FleetRunFailures` as `HaresSimulationError` with the ordered
`failures: list[str]` attribute and the existing
`"fleet simulation failed for N home(s): ..."` display, `FleetSink` as
`HaresSimulationError` preserving the cause text, and `InvalidShardPlan` as
`ValueError`. `Fleet.simulate(..., raise_on_failure=True)` raises the same
`FleetRunFailures` error with its `failures` attribute.

`Fleet::simulate_to_fragment` creates its fragment directory fresh (failing
closed when the destination already exists) and writes six uncompressed Arrow
IPC **File** format tables plus `manifest.json`, written last with
`create_new`:

- `homes.arrow`: one row per home in global order with `home_index`, `bldg_id`,
  `weight`, `status`, nullable `reason`, `steps`, `entered_fold`, metrics
  presence and values, health presence and counters.
- `fields.arrow`: one row per home field in original order with its per-home
  `field_index`, name, nullability and key-sorted metadata list.
- `periods.arrow`: one row per reduced-table period bucket in ascending order,
  including zero-field folded homes.
- `values.arrow`: every `(home, period, field)` cell in ascending order,
  including null cells.
- `aggregate.arrow` and `covered_weight.arrow`: shard-local tables for
  streaming consumers; coordinator merge recomputes them from the reduced rows.
- `manifest.json`: `format_version: 1`, `shard_index`, `shard_count`,
  `first_home`, `home_count`, informational `chunk_size`, `report_frequency`,
  `declared_alignment`, `fold_rows`, `time_grid` (or `null`),
  `resolved_offsets_s`, `selection_matched_names`,
  `selection_pattern_matched`, `schema_digest`, path-sorted `files` entries
  `{path, byte_len, row_count, sha256}`, and `complete: true`. The schema
  digest is lowercase-hex SHA-256 over canonical recursively key-sorted UTF-8
  JSON of the fragment format version, declared alignment and the report's
  selection, frequency and health policy; derived `fold_rows` and time-grid
  values are excluded so a coordinator can report semantic alignment or
  time-grid errors instead of a digest mismatch.

Each Arrow IPC file is written through a named temporary file in the fragment
directory, finished and flushed explicitly, hashed while streaming, and
persisted with `persist_noclobber`; `persist_noclobber` never overwrites but is
not claimed to be atomic on every platform: the new destination plus a
complete `manifest.json` is the validity boundary. Any handled error or failed
fragment run removes the incomplete staging directory and leaves no partial
fragment.

A runnable shard -> fragment -> merge workflow:

```python
from pathlib import Path

from hares import FleetShardPlan

work_dir = Path("fragments")
work_dir.mkdir(exist_ok=True)
plan = FleetShardPlan.contiguous(len(fleet), 2)
fragments = []
for spec in plan.ranges:
    target = work_dir / f"shard-{spec.shard_index}"
    summary = fleet.shard(spec).simulate_to_fragment(
        report,
        target,
        shard=spec,
        chunk_size=64,
        memory_budget_bytes=1_000_000_000,
        fixed_reserve_bytes=128,
    )
    print(summary.homes, summary.n_succeeded, summary.memory_usage.accounted_bytes)
    fragments.append(target)

merged = plan.merge_shards(report, fragments)
aggregate_frame = merged.aggregate.table()  # polars DataFrame
homes_arrow = merged.homes.arrow()          # Arrow PyCapsule stream export
```

Failure and zero-coverage policy: `Fleet::simulate_to_sink` is the only path
returning `NoCoveredWeightStream` when the covered ok weight is zero, before
`raise_on_failure` and before `on_aggregate`/`finish`. Every
`simulate_to_fragment` (`None`, `shard_count == 1` and `shard_count > 1`)
publishes a valid fragment at zero local ok weight when `raise_on_failure` is
false, preserving the actual status counts and all home rows; a zero-weight
fragment's aggregate and covered-weight tables carry their schema with zero
rows. `raise_on_failure=True` with failed homes (degraded homes are not
failures) returns `FleetRunFailures` before `on_aggregate`, `finish` or
manifest publication. Multi-shard producers defer unmatched-selection
validation to the coordinator and record their matched selection names and
pattern flag in the manifest; whole-fleet sink and unsharded or single-shard
fragment runs enforce it locally. `Some(spec)` on `simulate_to_fragment`
requires a pre-sliced fleet with exactly the shard's home count and a
`home_index_offset` of `None` or the shard's start, refusing any mismatch as
`InvalidShardPlan` rather than auto-slicing.

Memory budgets integrate with the streaming sinks: `FleetResultSink::accounted_bytes()`
contributes to `result_bytes` at chunk boundaries, opt-in failure string
retention is charged to `MemoryComponent::Results` before allocation, and
`FleetRunSummary.memory_usage` captures the final-result zeroed usage with its
diagnostic `process_memory` reading once at run end.

For a declared `Alignment.instant(...)`, every non-`RunPeriod` report
frequency applies one fleet-wide time-grid rule across single-process
simulation, shard/fragment producer slices, and coordinator merge: the common
window across all resolved-offset homes in that fleet (or producer slice) must
contain at least one whole reference period of the declared offset's calendar. A common window with no whole
period, or a checked-intersection overflow, fails as
`HeterogeneousTimeGrid` (Python `ValueError`) attributed to the fleet's first
resolved reference home on full-fleet simulation and merge; a shard producer
that rejects its own locally invalid slice may name its local reference home.
`Frequency.run_period()`, `Alignment.local_clock()`, and the undeclared
single-offset/implicit rules are unchanged, as are manifest format version 1
and fold/schema shapes.

### Coordinator merge

`FleetShardPlan::merge_shards(report, fragments, options)` and the
`Fleet::merge_shards` convenience wrapper merge verified fragment directories
into a read-only table-level `FleetMergedResult` (`aggregate`,
`covered_weight`, `homes`, `coverage`, `n_succeeded`, `n_degraded`,
`n_failed`) bitwise equal to a single-process `Fleet::simulate` result. The
plan-based coordinator holds no `Fleet` and zero `DwellingConfig`s. The
`Fleet` convenience method only derives that plan and does not build or run
any dwelling; callers that need the zero-`Fleet` coordinator should use the plan
directly after releasing the producer. The coordinator validates every
manifest structurally first (format version 1, complete, unique balanced
contiguous shard coverage, matching `first_home`/`home_count`, schema digest,
report frequency, declared alignment, safe relative file paths and listed
sizes before opening data tables), then validates global alignment and
time-grid parity, then global selection matching. It streams one fragment at a
time in global order, verifies every listed file's streaming SHA-256, checks
unique ascending `home_index`/`period_key_s`, contiguous field indices and
complete non-duplicated cells, checks each home's `periods * fields`
allocation bounds, replays only each home's fields and reduced period table
into the existing `FleetFold` in global home-index order, and never adds the
shard-local `aggregate.arrow` or `covered_weight.arrow` tables. Malformed or
tampered fragments fail closed as `MalformedShardFragment`/`ShardCoverage`
(both `ValueError` in Python) and close every reader.

`FleetMergeOptions` carries an optional `memory_budget` and
`raise_on_failure`. A budgeted merge checks fold cell growth
(`MemoryComponent::FoldCells`), result row-builder/table growth, transient
reduced tables and opt-in failure-list allocations (`MemoryComponent::Results`)
before they allocate. A zero global covered weight returns the legacy
`NoCoveredWeight` error with the full diagnostic homes table (all
`periods_folded == 0`) and actual status counts before `FleetFold::finish` and
before `raise_on_failure`; otherwise `raise_on_failure` returns
`FleetRunFailures` before finishing. Both `aggregate` and `covered_weight` are
recomputed from the reduced rows and the returned `homes` table matches the
legacy homes schema (fragment-only `home_index`/flag columns stripped,
conditional metric/health columns backfilled with nulls, and `periods_folded`
set to the global intersection count for entered homes and zero otherwise).

Python exposes `FleetMergedResult` (read-only getters wrapping tables in
`FleetTable`), `FleetShardPlan.merge_shards(report, fragments, *,
memory_budget_bytes=None, fixed_reserve_bytes=0, raise_on_failure=None)` and
`Fleet.merge_shards(...)` with the same keywords. Merge accepts only the
maximum and fixed-reserve budget keywords (`per_dwelling_bytes` is not
supported because no dwelling is charged), and `fragments` is a sequence of
fragment directory paths. Merge is out-of-core in homes x periods x fields and
reconstructs no full `HomeResult`, full `RunMetrics`, closure telemetry or
`zone_metrics`; `FleetFold` cells and the final Arrow tables remain in memory,
and Parquet is not a fragment or merge format.

Deferred and unclaimed scope: merge is table-level only (no full `HomeResult`,
full `RunMetrics`, closure telemetry, or `zone_metrics` reconstruction); there
is no Parquet fragment or merge format, no out-of-core `FleetFold`, and no
silent spilling. Memory budgets are accounted planning ceilings, not live RSS:
there is no hidden default ceiling, no live RSS enforcement, and no per-step
accounting or `/proc` read in budget checks or step loops. The recorded scale
evidence covers 10,000 homes in `docs/fleet-performance-measurements.md`;
million-meter support is not claimed until a separate synthetic million-meter
sitting is run and recorded.

Each table returned by `FleetResult` or `FleetMergedResult` is a `FleetTable`:
`table()` returns a polars `DataFrame` built from the Arrow stream, and
`arrow()` returns the exportable Arrow stream (sharing the batch buffers).
`FleetResult.homes` and `FleetMergedResult.homes` are one-row-per-home
`FleetTable` tables; by contrast `FleetRunSummary.homes` and
`FleetMemoryUsage.homes` are integer home counts. The table field names are
unchanged; use `.homes.arrow()` or `.homes.table()` when you need the rows.

A fragment directory and its Arrow IPC files are untrusted input at the
coordinator boundary: `manifest.json` is capped at 1 MiB, and each Arrow IPC
file's declared footer and record-batch block lengths are checked, together
with its streaming SHA-256 and regular-file/no-symlink handle, against the
actual file length and the decoder's bounded footer/block-metadata ceilings
before Arrow reads them. Inconsistent or oversized inputs fail closed as
`MalformedShardFragment`.

## Calibration

`CalibrationDwelling` evaluates a dwelling's configuration against
parameter overrides and returns the observations as Arrow IPC: the one
typed entry point for the override-build-plan-run-return transaction a
calibration sweep otherwise orchestrates by hand. The surface wraps a
built dwelling's configuration and never touches the dwelling itself.

```python
from hares import CalibrationDwelling, Dwelling, SimulationConfig

dw = Dwelling.from_hpxml(
    hpxml="path/to/building.xml",
    schedule="path/to/schedules.csv",
    weather="path/to/weather.epw",
    config=SimulationConfig(start_time="2019-01-01T00:00:00", duration=86400, time_res=900),
    defaults="path/to/HARES/defaults",
)
dw.initialize()

cal = CalibrationDwelling.from_dwelling(dw)
run = cal.evaluate(
    overrides={"PV": {"capacity_w": 9000}},
    observation_fields=["total_power_w", "outdoor_temp"],
    periods=[("2019-01-01T00:00:00", 30 * 86400), ("2019-07-01T00:00:00", 30 * 86400)],
    seed=7,
)
frame = run.arrow()            # the periods' observations, one row per step
ipc = run.ipc_bytes()          # the same table as the Arrow IPC stream's bytes
run.warmup_residuals()         # the periods' warm-up outcomes, in period order
```

What one call does, in order: the overrides and the periods validate
(typed, no dwelling built); one no-warm-up build freezes the observation
plan, so an unknown field fails with 0 run steps simulated, naming it;
then each period runs from a fresh immutable blueprint carrying the
merged overrides and the seed, the periods sequential on the calling
thread, one dwelling resident at a time. The overrides merge over the
configuration's own per equipment key, the caller's entries winning. The
same seed, overrides and periods reproduce byte-identical IPC, schema
ordering included.

The table carries a `period` column (the periods' indices), a
`timestamp` column (the local wall clock at each step's interval start,
milliseconds, the output frame's convention) and one float64 column per
observation field in the caller's order. A period's row count is the step
count its clock simulates, so the typical-year rule's skipped Feb 29
shortens a span exactly as it does an ordinary run. The schema's metadata
carries the contract: `hares:fields` and `hares:units` (the fields in
column order and each one's unit), `hares:seed`, `hares:periods` (each
period's local start at the site's UTC offset, its requested duration,
its simulated step count and the site's UTC offset), `hares:warmup` (the
periods' warm-up outcomes) and `hares:provenance` (each period's build
identity, catalogue digest, settings including the merged overrides,
input digests and replay blockers). The units are the engine's own unit
vocabulary's symbols; an actor telemetry channel's unit is the empty
string, the engine does not know it.

`warmup_residuals()` reads the engine's own `RunHealth.warmup` off each
finished period and reports it honestly: a disabled warm-up reads
`disabled` with no residuals, a one-day warm-up reads `ran` with no
residuals (no predecessor to diff against), an unconverged one reads its
days and its final day's residuals, and a converged one reads the
residuals it converged at.

The failure shape: every failure is the engine's own typed exception
class (a configuration mistake a `HaresConfigError`, an override the
equipment rejected a `HaresEquipmentError`, a failed step or finalisation
a `HaresSimulationError`, a failed batch callback a `HaresCallbackError`
with the raised object chained as `__cause__`), carrying the failing
`stage` and the `steps_simulated` as attributes and naming the step
count in the message. An evaluate with zero periods is refused outright:
empty output is never substituted for a run. The configuration's reports
ride every period's run, and `run.results` reads each period's finished
`RunResult`.

The source dwelling's runtime state is not part of what an evaluation
runs: registered actors, applied controls, an attached tariff and
stepped history live on the dwelling, not in the configuration, so an
evaluation is reproducible from the configuration alone.

## Changes in this release

Every callable, class and keyword added to, changed in or removed from
`hares._hares`: the itemized release notes live in
[CHANGELOG.md](../CHANGELOG.md), one section per release, newest first,
where the next release's changes go too. This document carries no
duplicate of that list.

## Troubleshooting

**`maturin develop` fails with linker errors**
Make sure Rust is installed via rustup and your toolchain is up to date:
`rustup update stable`

**`ImportError: cannot import name '_hares'`**
The extension hasn't been built yet. Run `uv run maturin develop`.

**Wrong Python version**
Maturin builds against the Python in the active virtualenv. Verify with
`uv run python --version`: it should be 3.12.x or 3.13.x.

## Numeric changes

- 2027-01-01: BESTEST Case 640 linear morning setback recovery. The new
  synthetic `[setpoints].heating_ramp_hours` declaration resolves through the
  canonical per-step `heating_setpoint` schedule column at 900 s, and
  `Ideal HVAC` consumes the canonical heating and cooling setpoint columns.
  Case 640 annual heating energy moves `2747.273725` to `2676.353785` kWh
  inside the unchanged Annex B8 [2403, 2682] kWh band, annual cooling
  `5702.961416` to `5706.376504` kWh, and peak/min zone temperature stays
  `27.00/10.00` C. Case 640 February 1 r moves `0.9951` to `0.9965` and RMSE
  `0.2584` to `0.2308` kWh, and the five Case 640 zero-ULP pins are
  re-measured; no band, tolerance, golden manifest, schema, or checkpoint
  version changed. The declared Fast profile-validation envelope was
  re-measured through the full release run against the updated Corpus A
  fixture: Corpus A SHA-256 moves to
  `5203da80aeb46672f339bf11a5ffa2ea1a2f677bdd4beb2fb0b888beb3b4390f`, Case
  640 accurate heating is `2676.353785` kWh and fast heating is `2858.657481`
  kWh, the A/B delivered-energy active median observed maximum moves
  `0.064112` to `0.067090`, Corpus C pooled temperature RMSE moves `0.175144`
  to `0.175076` C, and its per-home RMSE p95 moves `0.273472` to `0.271823`
  C. The envelope verdict stays `passed = false` on the same pre-registered
  ceilings.

- 2026-12-31: Window baseline emittance and experimental ScriptF interior-LWR
  split. The outdoor window site-baseline exterior film now uses the
  programmatically supplied Boundary emittance (defaulting to the 0.84 glass
  value), and the experimental ScriptF window interior-LWR split divides the
  interior film into the assembled boundary series rather than the rated
  Step-1 1/U. No parsed HPXML input and no synthetic TOML window declares an
  emittance; both currently always use the 0.84 default, and the split is
  energy-inert in production StarMesh, so no default output, frame digest,
  metric, health record, or golden manifest changed.

- 2026-12-31: Refreshed the golden `defaults_digest` values after rewording
  `python/hares/defaults/README.md` and `python/hares/defaults/ev/README.md`
  to name the distribution notice metadata instead of repository-relative
  links. No data value, schema, frame digest, metric value, health record, or
  resolved model changed; the digest tracks the defaults tree bytes, not
  numeric output.

- 2026-12-31: Refreshed the golden `defaults_digest` values after removing
  the unused EV CSVs from `python/hares/defaults/ev/` and adding
  `python/hares/defaults/README.md`. No frame digest, metric value, health
  record, or resolved model changed; the digest tracks the defaults tree
  bytes, not numeric output.

- 2026-12-31: Three representative Fast physics-profile golden fixtures were
  added with explicit `physics_profile = "fast"` and captured `.golden.json`
  headers: `fast_profile_dwelling_900s` (five-day 900 s dwelling),
  `fast_profile_fleet_300s` (two-day 300 s three-home same-offset fleet), and
  `fast_profile_resstock_hourly` (two-day hourly three-home ResStock 2025.1
  fleet). Their golden documents record the `fast` profile, live defaults
  digest, frame digests, and resolved products; the dwelling and fleet
  documents also carry run metrics. All fifteen manifests compare bitwise
  identical under `compare-all`: fourteen in the default lane and
  `full_year_900s_dst` in the `-F dst` lane. The twelve Accurate manifests and
  golden documents are unchanged; no schema or checkpoint version, ASHRAE
  band, tolerance, `THRESHOLD_RATIO` (`1.20`), or `ACCEPTED_RATIOS` changes.
- 2026-12-30: Heating-forcing `ModeOverride`s (`Heating`/`On` for simple
  heating; `HeatingHP`/`HeatingER`/`HeatingHPAndER` for heat pumps) own
  delivery when an ideal request is absent, zero, or wrong-sign, so the
  forced full-duty fallback runs (forced ER-only backup at its rated capacity,
  with the delivery predicate and dynamic-duct preview agreeing). Non-heating
  overrides do not create that exception: an arrived zero or wrong-sign request
  still holds the unit off. The golden and parity pins are unchanged.
- 2026-12-30: Warm-up diagnostics name every failing zone and check, and the
  daily peak HVAC load counts total sensible delivery (convective plus
  long-wave radiant). `WarmupResiduals` gains `failing_zones`, a list of
  `WarmupZoneResiduals` (`zone`, the four residuals, `failed_checks` as
  `WarmupCheck` values); it is serialized in JSON only when non-empty and
  defaults to empty when absent, so converged health records keep their JSON
  shape.
  The non-convergence warning names each failing zone with its failed
  checks. No warm-up criterion, tolerance, 100 W floor, pass/fail decision
  or physics changes: no shipped HVAC class reports a non-zero radiant HVAC
  gain, so the frames, metrics and resolved products of every golden are
  unchanged. The checkpointed `RunHealth.warmup` shape changes, so
  `CHECKPOINT_VERSION` advances from `43` to `44` with the pinned schema
  digest re-pinned and the fuzz checkpoint seeds refreshed. On the
  warm-up-diagnostics change alone, only the unconverged golden
  `der_pv_battery_ev_900s` carried `health.warmup.residuals.failing_zones`
  (zone 1 failing the daily cooling load check); under the exact
  interior-exchange physics that residual passes the load tolerance again,
  so the committed golden carries the
  converged residuals and no `failing_zones` entry, with frame digests,
  metrics, and resolved product unchanged.
- 2026-12-30: Explicit physics profiles (`accurate` default, `fast` explicit
  provisional opt-in) and the explicit-profile golden recapture. All twelve committed
  manifests now declare `physics_profile = "accurate"`, and their golden documents
  were re-captured cleanly with matching headers (payload
  digests unchanged from the exact interior-exchange capture; only the header
  `physics_profile` and `git_head` provenance moved):
  `consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`. `CHECKPOINT_VERSION`
  advances from `44` to `45` so `DwellingCheckpoint` carries the required
  top-level `physics_profile` (with the pinned schema digest re-pinned and
  fuzz seeds refreshed); `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`11`),
  `HARESFS\0 ENVELOPE_VERSION` (`4`), `RUNTIME_STATE_VERSION` (`2`), the
  ASHRAE bands, tolerances, `THRESHOLD_RATIO` (`1.20`), and `ACCEPTED_RATIOS`
  are unchanged. `accurate` remains the default and exact interior-exchange
  profile; `fast` is provisional and unadvertised with no measured envelope
  claim in this release, and no committed Fast golden manifests exist yet.
  A config whose `physics_profile` is absent now resolves to `accurate`;
  consumers needing the legacy simplified wiring opt in explicitly with
  `fast`, with no pre-exact bitwise compatibility promise (the retired slab
  floor-buoyancy projection is omitted).

- 2026-12-26: Multi-zone conditioned spaces and floating unconditioned indoor
  rooms. HPXML v4.2 `<Zones>/<Spaces>` and the canonical `ZoneManifest` sidecar
  declare multiple modelled zones with explicit multi-layer inter-zone
  partitions, Brown and Solvason doorway buoyancy mixing, Kiva 2D ground
  domains planned per connected foundation group, per-zone simultaneous
  design-day autosizing, per-zone outputs, and per-zone `ZoneMetrics` with
  `worst_zone_unmet_load_hours`. The thermal step composes doorway mixing
  exactly with the full-column Woodbury operator (and the experimental
  `PerStepTarp` diagonal path), the humidity solver consumes the same dry-air
  mass flow in a simultaneous SPD M-matrix solve, and the joint `K x K`
  ideal-HVAC solve reuses the step factorization. `THERMAL_SNAPSHOT_SCHEMA_VERSION`
  advances from `10` to `11` to persist sorted step-start doorway mixing
  records, per-zone mechanical ventilation flows, and the live ventilation
  roster's shared balance and direction, and `CHECKPOINT_VERSION`
  from `41` to `43` to persist the per-zone metrics plan and accumulators
  and the multi-head per-zone metric inputs and accumulators, with the pinned
  schema digest re-pinned and the fuzz checkpoint seeds refreshed;
  `HARESFS\0 ENVELOPE_VERSION` advances from `3` to `4`
  and no additional per-equipment checkpoint version changes for multi-zone
  state. Python step dictionaries drop the dead `zone_id.0 == 0` branch in both
  the dwelling and fleet paths and share one `ZoneLabelCache` with the output
  roster, so the first zone's key moves from `Temperature - Zone_1 (C)` to
  `Temperature - Indoor (C)` and a legacy attic zone's key moves from
  `Temperature - Zone_2 (C)` to `Temperature - Attic (C)`; multi-zone step
  keys use each zone's unique display name or canonical key. `Dwelling.zones`,
  `RunMetrics.zone_metrics`, `RunMetrics.worst_zone_unmet_load_hours`, and
  `FleetResult.zone_metrics` expose the same canonical identity, and
  `zone_manifest` is accepted on `DwellingConfig`, `Dwelling.from_hpxml`, and
  `DwellingBlueprint.from_hpxml`. Single-zone inputs keep the legacy scalar
  solver path and Rust output columns, with parsed Manual J design gains now
  feeding cooling autosizing; Python step dictionaries adopt the canonical
  single-zone keys described above.
- 2026-12-29: The StarMesh exact-T^4 interior longwave enclosure now excludes
  conditioned same-zone internal-mass surfaces, matching the radiation star
  built by `boundary_rc.rs`; internal mass keeps its TARP convection
  projection. `resstock_2025_fleet` was re-captured cleanly from the committed
  tree at `650c3177d` (`git_dirty=false`) and compares bitwise identical; all
  twelve committed golden manifests compare bitwise identical under the
  default and `-F dst` `compare-all` lanes, so no golden payload moved and no
  numeric pin changed. Generated synthetic clear-sky weather and
  metadata now follow the declared site override; an override without
  `utc_offset_h` resolves the offset from coordinates via timezone lookup and
  evaluates clear-sky solar at the resolved local standard time, with Denver
  only as the fallback site. EPW-backed synthetic site provenance reports the
  weather file, non-finite ground temperature overrides fail closed for both
  weather suppliers, and an inter-zone exterior solar absorptance override is
  rejected under StarMesh.
  `CHECKPOINT_VERSION` (`43`), `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`11`),
  `HARESFS\0 ENVELOPE_VERSION` (`4`), the ASHRAE bands, tolerances,
  `THRESHOLD_RATIO` (`1.20`), and `ACCEPTED_RATIOS` are unchanged.

- 2026-12-28: Window heat-gain diagnostics now include the dynamic ISO 15099
  interior convection and exact-T^4 interior longwave corrections at the
  committed glass and zone temperatures, and massless Kiva ground drivers
  include those corrected window-glass sources. Eleven manifests were
  re-captured cleanly from the clean committed tree at `c547592a7`
  (`git_dirty=false`) and compare bitwise identical under the default and
  `-F dst` `compare-all` lanes; `resstock_2025_fleet` is unchanged. The
  movements below are `envelope_loads_kwh.window_conduction_kwh`, rounded to
  three decimals: `consumer_shape_900s` -1328.779 => -1209.668 kWh;
  `der_pv_battery_900s` -20.003 => -15.304 kWh;
  `der_pv_battery_ev_900s` -6.244 => -5.071 kWh;
  `economizer_shoulder_season` -101.360 => -91.077 kWh, with 1344 cells in its
  `Window Heat Gain - Indoor (W)` frame column also corrected;
  `fleet_mixed_offset` home 0 -244.144 => -265.930 kWh, home 1
  -33.328 => -32.849 kWh, and home 2 -35.021 => -31.690 kWh;
  `fleet_same_offset_300s` home 0 -19.160 => -18.165 kWh, home 1
  -11.635 => -11.467 kWh, and home 2 -14.783 => -13.978 kWh;
  `full_year_900s_dst` -2711.289 => -2537.970 kWh;
  `full_year_hourly` -2758.530 => -2575.170 kWh;
  `leap_year_february_900s` -43.778 => -40.698 kWh;
  `month_boundary_billing_3600s` -195.265 => -190.331 kWh; and
  `weather_wrap_900s` -68.096 => -66.932 kWh. Other thermal-state results,
  the resolved equipment parameters, feature sets, and schema versions are
  unchanged (the defaults digest moves with the multi-head ZIP defaults).

- 2026-12-28: The envelope now closes its exterior and interior surface balances
  with the corrected exterior longwave balance, exact-T^4 StarMesh interior
  longwave radiation, unified two-sided TARP interior convection on every
  conditioned RC surface, and dynamic ISO 15099 interior window convection at
  the unified 0.84 emissivity, with the standard lightweight timber floor
  properties on the BESTEST fixtures. All twelve committed golden manifests
  were re-captured cleanly from the clean committed tree at `f078a27f5`
  (`git_dirty=false`) and compare bitwise identical under the default and
  `-F dst` `compare-all` lanes (`consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`). The defaults digest moves
  with the multi-head ZIP defaults; resolved equipment parameters and feature sets are unchanged. Every
  manifest's changed product is listed below, and each listed movement is
  rounded to three decimals from the committed golden value: `consumer_shape_900s` moves gross consumption
  13813.583 => 13736.449 kWh, envelope heating 1994.590 => 1663.889 kWh,
  envelope cooling 7619.384 => 7422.088 kWh, duct loss -1360.961 => -1432.719
  kWh, opaque conduction 4014.673 => 3511.017 kWh, comfort 8658.0 => 8679.25 h,
  and unmet 102.0 => 80.75 h (frame columns); `der_pv_battery_900s` moves gross
  159.487 => 161.626 kWh, envelope cooling 2.932 => 8.285 kWh, duct loss
  -0.644 => -1.819 kWh, comfort 161.5 => 159.75 h, and unmet 6.5 => 8.25 h
  (frame columns); `der_pv_battery_ev_900s` moves gross 245.974 => 233.930 kWh,
  envelope heating 0.0 => 0.944 kWh, envelope cooling 68.057 => 34.301 kWh,
  duct loss -8.439 => -4.108 kWh, comfort 161.25 => 159.25 h, and unmet
  6.75 => 8.75 h (frame columns); `economizer_shoulder_season` moves gross
  345.298 => 343.773 kWh, envelope heating 246.440 => 217.842 kWh, envelope
  cooling 17.485 => 16.211 kWh, and duct loss 46.511 => 40.977 kWh (frame
  columns); `fleet_mixed_offset` moves home 0 envelope heating
  1026.397 => 991.259 kWh, home 1 envelope heating 63.194 => 51.388 kWh, home 2
  envelope heating 107.440 => 89.390 kWh and duct loss 41.422 => 34.888 kWh
  (aggregate and homes columns); `fleet_same_offset_300s` moves home 0
  envelope heating 44.835 => 36.257 kWh and cooling 8.106 => 6.938 kWh, home 1
  heating 40.428 => 33.176 kWh and cooling 25.099 => 21.886 kWh, home 2 heating
  34.971 => 27.392 kWh and cooling 13.814 => 11.723 kWh (aggregate and homes
  columns); `full_year_900s_dst` moves gross 10978.961 => 10653.165 kWh,
  envelope heating 9122.575 => 8567.423 kWh, envelope cooling
  1218.354 => 1029.888 kWh, duct loss 1249.161 => 1187.319 kWh, comfort
  8631.75 => 8624.5 h, and unmet 128.25 => 135.5 h (frame columns);
  `full_year_hourly` moves gross 9576.751 => 9483.660 kWh, envelope heating
  7959.967 => 7402.450 kWh, envelope cooling 1600.060 => 1417.434 kWh, duct
  loss 1314.927 => 1235.599 kWh, comfort 8576.0 => 8579.0 h, and unmet
  184.0 => 181.0 h (frame columns); `leap_year_february_900s` moves gross
  170.618 => 165.030 kWh, envelope heating 210.339 => 198.205 kWh, duct loss
  32.285 => 30.423 kWh, comfort 96.0 => 95.75 h, and unmet 0.0 => 0.25 h
  (frame columns); `month_boundary_billing_3600s` moves gross
  362.542 => 360.791 kWh, envelope heating 774.565 => 736.659 kWh, and duct
  loss 156.132 => 148.491 kWh (billing and frame columns);
  `resstock_2025_fleet` carries no metrics rows and moves its aggregate product
  columns; and `weather_wrap_900s` moves gross 246.173 => 239.492 kWh,
  envelope heating 317.667 => 304.803 kWh, and duct loss 48.759 => 46.785 kWh
  (frame columns). `CHECKPOINT_VERSION` (`43`),
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`11`), `HARESFS\0 ENVELOPE_VERSION` (`4`),
  the ASHRAE bands, tolerances, `THRESHOLD_RATIO` (`1.20`), and
  `ACCEPTED_RATIOS` are unchanged.
- 2026-12-26: Combined 2D Kiva ground and live exterior-window tree. All twelve
  committed golden manifests were re-captured cleanly from the clean committed
  tree at `89a644188` (`git_dirty=false`) under the default and `-F dst`
  `compare-all` lanes (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_900s_dst`,
  `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`, and
  `weather_wrap_900s`). Representative movements from the Kiva-only base:
  `consumer_shape_900s` heating `2031.70` to `1994.59` kWh, cooling `7690.84`
  to `7619.38` kWh, comfort `8657.25` to `8658.00` h, unmet `102.75` to
  `102.00` h, and duct loss `-1364.82` to `-1360.96` kWh;
  `der_pv_battery_900s` cooling `9.3472` to `2.9322` kWh and comfort `162.5`
  to `161.5` h; `der_pv_battery_ev_900s` cooling `70.3911` to `68.0570` kWh;
  `economizer_shoulder_season` heating `249.763` to `246.440` kWh, cooling
  `17.587` to `17.485` kWh, and duct loss `47.1626` to `46.5114` kWh;
  `fleet_mixed_offset` aggregate heating `1075.55` to `1026.40` kWh;
  `fleet_same_offset_300s` home 1 heating `49.3559` to `44.8347` kWh and
  comfort `46.667` to `46.583` h; `full_year_900s_dst` heating `9298.29` to
  `9122.58` kWh, cooling `1274.76` to `1218.35` kWh, comfort `8634.0` to
  `8631.75` h, and unmet `126.0` to `128.25` h; `full_year_hourly` heating
  `8141.90` to `7959.97` kWh, cooling `1661.78` to `1600.06` kWh, and comfort
  `8577.0` to `8576.0` h; `leap_year_february_900s` heating `213.770` to
  `210.339` kWh; `month_boundary_billing_3600s` heating `792.384` to `774.565`
  kWh; `weather_wrap_900s` heating `324.848` to `317.667` kWh; and
  `resstock_2025_fleet` moved its aggregate product digest with metrics and
  health unchanged. The three OCHRE parity actual anchors that moved beyond the
  two-sided 2 % drift lock were re-pinned to the measured values:
  `cz6b_resistance_res_wh` HVAC `4.795982477248857` to
  `5.943732621040772` kWh and total site `5.11634226877695` to
  `6.264092412568871` kWh (against the unchanged `6.383620372011027` and
  `6.703980163539126` kWh references), and `resstock_bldg0112631_24h` HVAC
  `53.54789340197004` to `48.05583392780458` kWh (against the unchanged
  `49.49825969060918` kWh reference); the other recorded anchors remain inside
  the 2 % drift lock. `CHECKPOINT_VERSION` (`41`),
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`10`), `HARESFS\0 ENVELOPE_VERSION` (`3`),
  the ASHRAE bands, tolerances, `THRESHOLD_RATIO` (`1.20`), and
  `ACCEPTED_RATIOS` are unchanged.
- 2026-12-25: `GroundDomainState` temperature vectors encode in human-readable
  JSON as one padded standard-base64 string of packed little-endian `f64` bit
  patterns, failing closed on non-finite values on both encode and decode,
  while binary postcard and the schema-reflection trace keep the plain
  `Vec<f64>` encoding (`CHECKPOINT_VERSION` stays 41 and
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays 10);
  `DwellingCheckpoint::validate_for_json` walks `thermal.ground_domains` and
  rejects non-finite cell or pending-interface temperatures. The banded
  Cholesky weather-history solver reuses one call-local scratch across all
  five solves, hoists state-independent matrix assembly out of the Newton
  loop, computes the residual with the five-point stencil, and scales the
  factor and triangular solves by reciprocal pivots, leaving
  `kiva_2d/init_weather_history` at a 0.26 ms median (was 0.42 ms). The
  ground-domain initialization cache, which had zero hits across distinct fleet
  dwellings, is removed.
  Reciprocal scaling moves initialized soil temperatures by ~1-2 ULP: ten
  golden manifests re-capture cleanly from a clean committed tree
  with `git_dirty=false` under the default and `-F dst` `compare-all` lanes
  (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`, and
  `weather_wrap_900s`), while `fleet_same_offset_300s` and
  `resstock_2025_fleet` stay bitwise identical. Golden energy metrics move by
  at most `2.5430876513414197e-14` relative and `3.387867764104158e-11 kWh`
  absolute (at `consumer_shape_900s`
  `metrics[0].envelope_loads_kwh.hvac_heating_kwh`), discrete health
  counters are unchanged, and no control threshold flips.
- 2026-12-25: Live outdoor-window exterior skin solve and Woodbury coupling
  cleanup. `evaluate_live_window_skin` now solves the series balance in the
  signed cube-root coordinate `y = cbrt(T_s - T_ext)` with the bracketed
  safeguarded-Newton kernel to a certified `<= 1e-13 K` temperature bracket
  instead of the serial Picard loop that stopped at a `1e-12` step, hoists
  construction-time window constants into a sidecar table with the sub-floor
  film fallback warning emitted once at construction, keys the exact-input
  window memo on the determining `(t_ext, wind_speed, wind_dir, t_zone)` bits
  (sky temperature does not enter the skin solve), and caches its derived
  conductance residual and `U_live / h_out_live` ratio. Per-model
  zero-transfer input columns are precomputed once at construction and
  validated inert candidates are omitted from the active Woodbury system, so
  active scalar couplings skip the nested `m x m` factorization and step work
  while inert-only fixtures keep the two-term balance gain layout. Both
  mechanisms move outputs only at floating-point round-off scale: the tighter
  certified skin solve and the `m = 2 -> m = 1` scalar-solve rounding difference.
  All 12 committed golden manifests moved within that bound and were
  re-captured cleanly from the committed tree (`git_dirty=false`); a second
  clean recapture after inlining the evaluation body of the same certified
  kernel moved eight of them by the same round-off scale. Across both
  captures `frame_golden delta` showed zero schema, row-count, validity, or
  discrete mode changes across the moved columns and metrics: relative column
  movement stayed below `1e-11` on non-near-zero cells (largest measured
  margins `8.7e-12` and `1.2e-12` on `consumer_shape_900s`, and `2.5e-13` and
  `1.2e-13` on `full_year_900s_dst`), while the near-zero
  `economizer_shoulder_season` `Zone Air Heat Balance Residual (W)` column
  (191 cells, max `7.9e-12 W`) stayed within `8e-12 W` absolute (round-off
  scale for that cancellation column; relative movement `1.813`). The 12 re-captured manifests are `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`. The same change re-pinned six
  BESTEST outputs by 1-3 ULP: Case 640 heating load and energy (1 ULP), Case
  900 heating load and energy (2 ULP) and cooling load (1 ULP), and Case 900FF
  minimum zone temperature (3 ULP); every other active pin, including 195 and
  395, is unchanged (causal record: `tests/bestest/mod.rs::zero_ulp_pin`).
  `CHECKPOINT_VERSION`, `THERMAL_SNAPSHOT_SCHEMA_VERSION`, `ENVELOPE_VERSION`,
  the ASHRAE bands and tolerances, `THRESHOLD_RATIO`, and `ACCEPTED_RATIOS`
  are unchanged.

- 2026-12-24: Every real HVAC class now runs solver-driven load-to-setpoint
  control at every timestep, retiring the sub-300 s proportional-band duty and
  its netted internal-gain correction. The 60 s movements recorded below come
  from default-path measurements on this branch. In the Python OCHRE parity
  records the OCHRE side is unchanged and the HARES actual side moves: the 24 h
  heating energy is `24.4701` kWh (was `22.0459`, OCHRE `30.9974`), the 24 h
  total site energy is `45.8775` kWh (was `43.4534`, OCHRE `43.0500`), the 48 h
  thermal-trace heating energy is `22.7712` kWh (was `20.6495`, OCHRE
  `47.052`), the worst 6 h zone divergence is `2.2492` C (was `2.1901`), the
  48 h mean is `0.4836` C (was `0.4450`), the overnight worst is `1.1470` C
  (was `1.0564`), and the overnight mean is `0.4600` C (was `0.4232`); the
  window-solar records are unchanged. The Rust parity references were
  regenerated with OCHRE HVAC on its ideal load-to-setpoint path (water
  heaters stay on OCHRE's default path), so the comparator runs the same
  control law on both sides: the conditioned-zone mean absolute error measures
  `0.065004` C on `cz2a_pv_ev` (was `1.053321`), `0.065011` C on
  `cz4a_ashp_hpwh` (was `1.053108`), and `0.081125` C on
  `cz4a_ashp_hpwh_active` (was `1.044741`), whose pre-existing attic lock
  re-anchors to the measured `1.619794` C under the control-law change and
  1.654315 C with the 2D Kiva ground domains (was `1.541979`), and the
  `resstock_bldg0112631_24h` reference anchors re-anchor to the measured
  `49.49825969060923` kWh HVAC energy and `0.18251371215560605` kW peak (the
  HARES actual side re-anchors to `53.54789340197004` kWh and
  `0.920574626213201` kW with the 2D Kiva ground domains; its water-heating
  actual re-anchors to `12.660668448000237` kWh). The `resstock_2025_fleet`
  golden manifest recaptures for the intended 60 s control-law change (8
  aggregate product digests move, metrics stay empty); the 2026-12-23 compact
  2D Kiva ground domains entry records the ten manifests that move again.
  Public control variants, `CHECKPOINT_VERSION` (`40`),
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`9`), the per-equipment checkpoint
  versions, and `HARESFS\0 ENVELOPE_VERSION` (`3`) are unchanged by the
  control-law change; the 2026-12-23 compact 2D Kiva ground domains change
  advances the global pins to 41 and 10 and the air-conditioner and
  heat-pump-heater per-equipment pins to 10 and 11. The existing Python control-signal API is unchanged:
  `Signal.NonHvacZoneInput` remains accepted as a documented no-op for
  built-in HVAC and stays usable by custom equipment. The separate Kiva
  `initialize_from_weather_history` spring and summer start defect is repaired
  as recorded in the 2026-12-23 compact 2D Kiva ground domains entry; the
  control-law figures in this entry did not include that repair.
- 2026-12-23: Dynamic-ducted cooling now holds off only when sensible or net
  total enthalpy delivery is non-cooling, rather than whenever humid duct
  leakage adds positive latent heat. Ideal reachability searches lower
  admissible operating points when the maximum-sensible point is
  latent-dominated and certifies the selected point through the committing
  control and duct composition. `consumer_shape_900s` was re-captured cleanly
  from the committed tree at `0847993f7` with `git_dirty=false`; the first
  changed step now runs the air conditioner at `0.7221498205857758 kW`
  instead of holding it off, annual cooling delivery is
  `3677.2552065204304 kWh` instead of `3670.823396158762 kWh`, unmet load is
  `101.75 h` instead of `103.75 h`, and comfort time is `8658.25 h` instead of
  `8656.25 h`.
- 2026-12-23: Compact 2D Kiva ground domains for HPXML slabs and below-grade
  foundation walls. One deterministic `GroundDomain2D` per connected
  foundation group resolves the soil in a compact 2D finite-volume section
  (`L_p = A / P_exposed`, 40 m adiabatic far field, 40 m adiabatic deep
  boundary, graded mesh with 0.2 m minimum cell, preallocated Peaceman-
  Rachford ADI and Thomas scratch) driven by physical HPXML soil `k` and
  diffusivity (`rho * cp = k / alpha`) and by the optional
  `overrides["envelope"]["soil_volumetric_heat_capacity_j_m3_k"]` finite
  positive override, which fails closed on `null`, non-numeric, non-finite,
  zero, or negative values on both `Dwelling` and `DwellingBlueprint`.
  Slabs and below-grade walls keep their real concrete, carpet, whole-slab
  insulation, and typed wall layers with no ISO `r_fictitious` or `z_eq`;
  programmatic `Floor` boundaries and BESTEST stayed on the legacy Kusuda
  driver with 0-ULP unchanged results at that change, and the ISO 13370
  functions remain analytical oracles. The later Section 7 conformance
  correction moved the active BESTEST fixtures to raised-floor `Outdoor`
  boundaries and re-measured their pins. Per-step coupling advances HARES against the
  start-of-step soil interface temperature, applies the equal-and-opposite
  exterior-face flux to the mapped soil face, and advances the domain by
  exact `dt_s` only on a committed integrate, with bitwise rollback on
  failure. `THERMAL_SNAPSHOT_SCHEMA_VERSION` advances from `9` to `10` and
  `CHECKPOINT_VERSION` from `40` to `41`; the air-conditioner and
  heat-pump-heater per-equipment checkpoints advance from `9` to `10` and
  `10` to `11` to persist `startup_reset_count`; `ThermalSnapshot` serializes
  soil temperatures and pending interface state in deterministic construction
  order and validates schema version, domain count, lengths, finiteness,
  and mapping before mutating state, and checkpoints written by earlier
  builds are rejected with a version-mismatch error. `Dwelling.resolved_model()`
  reports `"Kiva 2D slab"` and `"Kiva 2D foundation wall"` resistance sources
  with their real layers. Weather-history initialization uses an annual-mean
  dry-bulb deep-ground steady baseline and four 30-day block-averaged lead-in
  steps covering `start_day - 120` through `start_day` with a seasonal indoor
  boundary, replacing the single-day no-solar steady solve
  and three steps stopping 30 days early that collapsed spring and summer
  start cooling. Ten golden manifests re-captured cleanly from a clean
  committed tree with `git_dirty=false` under the default and `-F dst` `compare-all` lanes
  (`fleet_same_offset_300s` and `resstock_2025_fleet` stay bitwise
  identical): `consumer_shape_900s` heating 2284.17 to 2031.70 kWh, cooling
  3677.26 to 7690.84 kWh, comfort 8658.25 to 8657.25 h, and duct loss
  34.4743 to -1364.82 kWh; `der_pv_battery_900s` cooling 6.8987 to 9.3472
  kWh, comfort 163.75 to 162.5 h, and duct loss -1.5146 to -2.0521 kWh;
  `der_pv_battery_ev_900s` heating 6.6026 to 0.0 kWh, cooling 30.0815 to
  70.3911 kWh, comfort 163.5 to 161.0 h, and duct loss -2.7167 to -8.7285
  kWh; `economizer_shoulder_season` heating 228.003 to 249.763 kWh, cooling
  22.5507 to 17.5873 kWh, and duct loss 41.878 to 47.1626 kWh;
  `fleet_mixed_offset` home 1 heating 60.2749 to 65.8815 kWh, home 2 heating
  102.995 to 109.554 kWh, and home 2 duct loss 39.2408 to 42.2260 kWh;
  `full_year_900s_dst` heating 10355.83 to 9298.29 kWh, cooling 576.849 to
  1274.76 kWh, duct loss 1518.00 to 1269.14 kWh, and comfort 8655.25 to
  8634.0 h; `full_year_hourly` heating 9096.48 to 8141.90 kWh, cooling
  825.883 to 1661.78 kWh, duct loss 1684.14 to 1340.43 kWh, and comfort
  8593.0 to 8577.0 h; `leap_year_february_900s` heating 197.313 to 213.770
  kWh and duct loss 30.2859 to 32.8119 kWh; `month_boundary_billing_3600s`
  heating 747.152 to 792.384 kWh and duct loss 150.606 to 159.724 kWh; and
  `weather_wrap_900s` heating 298.301 to 324.848 kWh and duct loss 45.7867
  to 49.8614 kWh. All 13 Rust parity fixtures and BESTEST pass; the
  recorded two-sided 2 percent parity anchors re-anchor to the measurements
  with the 2D Kiva ground domains (`cz4a_ashp_hpwh_active` attic MAE 1.654315 C,
  `cz6b_resistance_res_wh` 4.795982/6.383620 kWh HVAC and
  5.116342/6.703980 kWh total site, and `resstock_bldg0112631_24h` HVAC
  actual 53.547893 kWh / 0.920575 kW peak and water-heating actual
  12.660668 kWh), and the Rust parity references keep OCHRE on its ideal
  load-to-setpoint path. The Python OCHRE parity suite passes (20 passed, 7
  strict xfails); the 24 h BEopt OCHRE heating record moves from the
  control-law value 24.4701 to 24.0117 kWh and the total from 45.8775 to 45.4191 kWh,
  while the OCHRE side and the water heating record are unchanged. The 48 h
  BEopt OCHRE trace records re-pin under the
  unchanged 2 percent two-sided margin: 48 h heating `22.7712` to `24.8884`
  kWh, worst 6 h zone divergence `2.2492` to `2.1208` C, 48 h mean `0.4836`
  to `0.4492` C, overnight worst `1.1470` to `1.1403` C, and overnight mean
  `0.4600` to `0.4315` C. The observe-build conditioned ideal winter oracle's
  500 W ballpark heating bound moves to 600 W for the measured 489 W
  compact-Kiva floor-coupling difference (total heating-mean delta 543 W).
  The cz4a diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures from
  the live run for this Kiva initialization repair: all 60 of 60 data rows
  move, with the first step's zone 1 thermal gain moving from `11842.3` to
  `11817.1` W. The external 42-home `DSE = 1.0` EnergyPlus
  comparison recorded for the pre-repair full-year runs scored all 42 homes
  `ok`, with a pre-DSE cooling-load median residual of +0.53 percent for all
  19 Slab homes (-0.36 percent over the 4 natural `DSE = 1.0` Slab homes)
  and -7.76 percent for all 7 Heated Basement homes. The post-repair 42-home
  `DSE = 1.0` EnergyPlus Tier 1B comparison scores 38 of 42 homes `ok`,
  matching the base count, with the same 4 pre-existing adapter failures
  remaining unscored; `bldg0005659` is restored to `ok`, all 37 previously
  scored homes are unchanged from the prior branch head, and research findings
  fall from 40 to 11 across all 42 homes (36 to 9 on the 37 previously
  scored). Delivered cooling residual versus EnergyPlus moves from -17.19 to
  -1.60 percent, net electric from -6.71 to -2.61 percent, full RMSE mean from
  0.545640 to 0.505634 kW (31 improved, 7 worse), and mean absolute NMBE from
  7.96 to 3.40 percent. Delivered heating aggregate bias moves from +0.41 to
  -4.84 percent (+0.28 to -4.87 percent on the 37 previously scored homes)
  while per-home heating mean absolute error improves from 36.05 to 22.88
  percent; the heating median abs error moves from 9.60 to 10.91 percent, and
  7 homes have higher full RMSE. Both canonical NIST NZERTF Year 1 and Year 2
  fixtures initialize and run with converged warmups and zero health
  counters: Year 1 HVAC moves from 3227.253 to 3289.066 kWh (+1.92 percent),
  Year 2 HVAC from 3643.761 to 3583.448 kWh (-1.66 percent), and Year 2
  dehumidifier from 589.686 to 403.030 kWh (-31.65 percent). Indoor 20-probe
  RMSE rises from 0.8286 to 0.9462 C (Year 1) and from 1.0335 to 1.1217 C
  (Year 2), increasing the pre-existing warm bias by about 0.11 and 0.10 C.
  The measured intrinsic Kiva cost is
  0.72 microseconds per `kiva_2d/adi_step` on the slab geometry, 0.92
  microseconds per `kiva_2d/adi_step_basement` on the 194-cell basement
  geometry, and 0.26 milliseconds for annual weather-history initialization.
  The full interleaved screen round pairs 131 benchmarks with 0 regressions
  and 0 screen flags; the 3 new `kiva_2d` benchmarks are unpaired against
  base. Host glibc 2.39 sensitive 3-round medians are
  `single_building/1_year` 1.138 (rounds 1.138, 1.145, 1.123; median within
  the 1.15 local guard), `single_building/30_day` 1.118,
  `fleet_snapshot/json_snapshot/10` 1.068, and
  `fleet_snapshot/json_snapshot/500` 1.020. CI image glibc 2.43 paired runs
  give `fleet_snapshot/json_snapshot/500` 1.017 median across 10 rounds
  (range 0.944-1.103) and `json_snapshot/100` 1.119 across 3 rounds. A host
  glibc 2.39 3-round `json_snapshot/100` check saw two allocator-trim
  outliers (1.290, 1.304, then 1.024), while fixed 10-round medians remained
  1.085 on host glibc 2.39 and 1.102 under glibc 2.43, reflecting
  per-process glibc trim/page-fault sensitivity in single rounds. Every other
  measured median remains within the standing 1.20 gate with no accepted-ratio
  exemptions and the local 1.15 guard unchanged. Duct-loss diagnostics now
  follow the active delivery direction: `HVAC Duct Losses (W)` is a
  nonnegative net duct-loss magnitude
  clamped at zero on a net gain, while `Duct Loss Heat Gain - Indoor (W)` is
  signed by heating or cooling and zero when duct-zone exchange assists the
  active delivery direction (duct heat gain to the airstream in heating, or
  duct heat removal from the airstream in cooling). A smaller duct-zone heat gain no
  longer hides a larger net loss elsewhere in the delivery, while the physical
  exchange remains in the duct-zone energy balance; no golden manifest moves
  because none reaches that state.

- 2026-12-24: Net-area material layers and live outdoor fenestration
  exterior balance. `hares_input::hpxml::MaterialLayer` no longer carries a
  duplicated `area_m2`; the envelope conversion sources every `LayerInput`
  area from its parent `Boundary.area_m2`, so window, skylight, and door
  deductions and foundation-wall splits can no longer leave glazed walls
  assembled at gross area. `window_u_factor_decomposition` shares a single
  `window_exterior_film_r_nfrc` correlation, outdoor fenestration takes a
  site-average combined exterior film baseline (DOE-2 convection at the
  terrain- and height-corrected annual local wind plus linearised glass
  radiation at the site mean ambient), and the runtime window branch solves
  the live exterior glass skin with DOE-2 convection and exact linearised
  longwave. The live conductance residual `(U_live - U_base) * A` enters the
  full-column Woodbury coupling on the window zone column, the sky
  correction scales by `U_live / h_out_live`, and window exterior conduction
  diagnostics add the residual so `window_heat_gain_w` reports
  `U_live * A * (T_out - T_zone)`. Design-day sizing keeps the site-average
  baseline `u_base` because the sizing API takes no design-day wind speed;
  DC-gain autosizing still skips windows. Window interior longwave splits
  stayed on the rated Step-1 U-factor decomposition rather than the assembled
  site-film resistance. The six lightweight BESTEST fixtures' 25 mm timber
  floor layer now carries the ASHRAE 140 Table 5-2 / 7-1 and NREL
  BESTEST-GSR properties (650 kg/m3, 1200 J/(kg K)): 19,500 J/(m2 K) areal
  capacitance, unchanged 0.178571 m2 K/W, and two diurnal RC sub-layers
  instead of one, while the four heavyweight fixtures stay bitwise
  unchanged. Re-measured BESTEST values: Case 600 heating `4532.73` and
  cooling `5882.85` kWh, Case 640 heating energy `2790.49` kWh, Case 650
  cooling `4732.57` kWh, Case 900 heating `1862.98` and cooling `2564.34`
  kWh, Case 920 heating `3609.65` and cooling `2949.31` kWh, Case 950
  cooling `821.39` kWh, Case 195 heating `4353.11` and cooling `699.77` kWh,
  Case 395 heating `4918.63` and cooling `10.44` kWh, Case 600FF peak
  `66.01` C and minimum `-12.83` C, Case 900FF peak `44.73` C and minimum
  `0.73` C. Cases 600 and 650 cooling and the Case 600FF peak enter their
  Annex B8 bands, the Case 600FF minimum moves further inside its band, and
  Case 900FF `44.73` and `0.73` stay inside theirs, without any band change.
  The cz4a
  diagnostics pin (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`)
  is re-captured on the combined tree (first row `zone1_thermal_gain_w`
  `11842.3` to `11816.6`, `zone2_temp_c` `-3.8932` to `-3.8903`,
  `opaque_solar_lwr_w` `-10195.6` to `-10197.2` W). A ducted HPXML
  `ElectricResistance` heating system now resolves as an `Electric Furnace`,
  so the declared forced-air distribution and supply fan enter the heating
  balance instead of being discarded as a ductless baseboard; this moves
  `cz6b_resistance_res_wh` to residuals of `4.47` and `4.26` percent
  against its established `23.1` and `21.9` percent bounds. The other
  executed Rust OCHRE parity checks pass; `cz4a_ashp_hpwh_active` recorded
  attic MAE moves `1.619794` to `1.644558` C, and
  `resstock_bldg0112631_24h` recorded HVAC actual moves `58.4439` to
  `53.6981` kWh while annual water-heater actual moves `13.3640` to
  `13.1882` kWh.
  All 12 golden manifests re-capture cleanly from the committed
  tree (`git_dirty=false`, identical under default and `-F dst`
  `compare-all`; `consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_900s_dst`,
  `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`, and
  `weather_wrap_900s`), with representative movements
  `consumer_shape_900s` gross consumption `12364.3805` to `12335.5918` kWh
  (comfort `8658.25` to `8656.25` h, unmet `101.75` to `103.75` h, cooling
  COP `2.2986` to `2.2905`, duct loss `34.4743` to `36.2218` kWh),
  `full_year_hourly` gross `9351.0068` to `9318.3641` kWh (cooling COP
  `1.4753` to `1.4248`, comfort `8593.0` to `8600.0` h, duct loss
  `1684.1366` to `1659.3037` kWh), `full_year_900s_dst` gross
  `11312.4802` to `11211.2493` kWh (comfort `8655.25` to `8665.25` h,
  unmet `104.75` to `94.75` h, duct loss `1518.0011` to `1498.0275` kWh),
  `fleet_same_offset_300s` home 1 gross `38.3472` to `38.5715` kWh,
  and `resstock_2025_fleet` moving seven aggregate product columns.
  No ASHRAE band or tolerance and no global schema changed. The cz6b parity
  bounds remain `23.1` and `21.9` percent, and both measured residuals sit
  inside them. `CHECKPOINT_VERSION` stays `40`,
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays `9`, and the fleet envelope version
  stays `3`.

- 2026-12-22: Pre-thermal non-HVAC port refresh, dual-bound ideal HVAC
  control, and BESTEST gross south-wall and rural-terrain geometry. The
  dwelling pipeline refreshes the thermal solver's prepared non-HVAC port
  background to the current ports after independent and electrical equipment
  step and re-solves and re-dispatches ideal capacities before thermal
  equipment runs in both the legacy and coordinated pipelines; the legacy
  pipeline retains the previous step's thermal-stage late-arrival estimate
  while the coordinated pipeline clears the stale late delta, so a transient
  appliance turning off does not overcool past the thermostat cut-out and drop
  cooling for a step while legacy duct and water-heater jacket losses still
  reach the ideal solve. `IdealHvac`
  resolves both bounds of a non-degenerate comfort band in one step (replacing
  the 1e-9 C round-off slack on the cooling bound) and delivers the signed
  capacity of the bound the step would cross, reports the operating mode
  matching the signed capacity, preserves the signed request across an
  immediate checkpoint restore and re-save, clears armed capacity on control
  errors, and dynamic-ducted heating
  holds off a net-negative-latent tiny request instead of publishing a
  negative heating output. The active BESTEST fixtures declare the gross
  21.6 m2 south wall (9.6 m2 net opaque south wall after the 12.0 m2 of south
  windows) and the flat-open rural site terrain. Re-measured on the combined
  tree: Case 600 heating `5410.42` and cooling `6064.25` kWh, Case 640
  heating energy `3460.41` kWh, Case 650 cooling `5134.54` kWh, Case 900
  heating `2349.66` and cooling `2332.23` kWh, Case 920 heating `4236.72`
  and cooling `2843.15` kWh, Case 950 cooling `756.98` kWh, Case 195 heating
  `4359.94` and cooling `706.59` kWh, Case 395 heating `4935.94` and cooling
  `15.76` kWh, Case 600FF peak `67.15` C and minimum `-13.56` C, and Case
  900FF peak `43.10` C and minimum `-0.12` C. Case 600 and Case 900 cooling
  sit inside Annex B8; Case 650 and Case 950 cooling remain above their B8
  ceilings, the heating rows remain above their B8 ceilings, and Case 900FF
  peak sits just below its B8 floor; no band was widened. The annual
  3600/900/300 s sweeps converge within bound on all cases (Case 600 heating
  `5410.42`/`5397.22`/`5406.93` kWh, cooling `6064.25`/`6081.30`/`6106.72`
  kWh; Case 900 heating `2349.66`/`2321.36`/`2317.99` kWh, cooling
  `2332.23`/`2329.53`/`2337.22` kWh; Case 650 cooling
  `5134.54`/`5108.80`/`5120.86` kWh; Case 950 cooling
  `756.98`/`749.72`/`750.77` kWh). Annex A3 re-measures Case 600 February 1
  RMSE `0.3538` kWh and July 14 RMSE `0.2143` kWh, Case 640 February 1 RMSE
  `0.4030` kWh, Case 900 February 1 RMSE `0.3382` kWh and July 14 RMSE
  `0.1376` kWh, Case 640 - Case 600 heating `-1950.01` kWh, Case 900
  heating `2349.66` kWh and cooling `2332.23` kWh, Case 920 - Case 900
  heating `1887.07` kWh and cooling `510.92` kWh, Case 950 - Case 900
  cooling `-1575.25` kWh, and Case 650 - Case 600 cooling `-929.71` kWh.
  The rebuilt 42-home EnergyPlus Tier 1B oracle eliminates the one-step
  cooling-dropout explosion (for example bldg 2344 from 172 to 0, bldg 3243
  from 164 to 0, bldg 54372 from 85 to 16, bldg 30808 from 42 to 3), improves
  26 of 38 evaluated homes' 15-minute electric RMSE relative to the prior
  branch head, and shows no new systematic annual bias (median base-to-new
  cooling change `+0.79` percent and heating change `-1.03` percent).
  Eleven frame and fleet golden manifests re-captured cleanly from the
  committed tree with `git_dirty=false` under default and `-F dst`
  `compare-all` (`resstock_2025_fleet` stays bitwise identical): every moved
  product digest changes, with representative metric movements
  `consumer_shape_900s` (comfort 8655.50 to 8656.25 h, duct loss 36.1670 to
  35.6597 kWh, cooling 3671.02 to 3670.82 kWh), `der_pv_battery_900s` (duct
  loss -1.5127 to -1.5083 kWh), `der_pv_battery_ev_900s` (comfort 163.50 to
  163.25 h, duct loss -2.7191 to -2.6845 kWh, cooling 30.147 to 29.935 kWh),
  `economizer_shoulder_season` (cooling 22.641 to 22.414 kWh, heating
  228.088 to 228.627 kWh), `fleet_mixed_offset` (comfort 163.0 to 168.0 h,
  heating 1075.63 to 1087.85 kWh), `fleet_same_offset_300s` (comfort 46.67
  to 46.75 h, cooling 7.619 to 7.642 kWh), `full_year_hourly` (comfort
  8568.0 to 8593.0 h, duct loss 1687.18 to 1683.94 kWh, cooling 813.01 to
  826.49 kWh), `leap_year_february_900s` (comfort 96.00 to 95.75 h, heating
  198.484 to 197.687 kWh), `month_boundary_billing_3600s` (heating 747.153
  to 747.271 kWh), `weather_wrap_900s` (heating 298.135 to 298.561 kWh), and
  `full_year_900s_dst` under `-F dst` (comfort 8656.75 to 8602.00 h, duct
  loss 1517.51 to 1512.73 kWh, heating 10355.03 to 10314.86 kWh, cooling
  579.851 to 568.607 kWh).

  Retaining the legacy pipeline's thermal-stage late estimate moved inputs
  again, so the eleven moved frame and fleet manifests were re-captured once
  more cleanly from the committed tree (`git_dirty=false`) under default and
  `-F dst` `compare-all`; `resstock_2025_fleet` stays bitwise identical.
  Relative to the prior recapture, representative movements are
  `consumer_shape_900s` (duct loss 35.6597 to 35.6596 kWh, cooling 1597.8831
  to 1597.8827 kWh), `der_pv_battery_900s` (duct loss -1.5083 to -1.5146
  kWh), `der_pv_battery_ev_900s` (comfort 163.25 to 163.50 h, duct loss
  -2.6845 to -2.7167 kWh, cooling 29.935 to 30.082 kWh),
  `economizer_shoulder_season` (cooling 22.414 to 22.551 kWh, heating 228.627
  to 228.003 kWh), `fleet_mixed_offset` (heating 1087.85 to 1075.55 kWh),
  `fleet_same_offset_300s` (comfort 46.75 to 46.67 h, cooling 7.642 to 7.619
  kWh), `full_year_hourly` (duct loss 1683.94 to 1684.14 kWh, cooling 826.49
  to 825.88 kWh), `leap_year_february_900s` (heating 197.687 to 197.313 kWh,
  duct loss 30.343 to 30.286 kWh), `month_boundary_billing_3600s` (heating
  747.271 to 747.152 kWh, duct loss 150.630 to 150.606 kWh),
  `weather_wrap_900s` (heating 298.561 to 298.301 kWh, duct loss 45.8265 to
  45.7867 kWh), and `full_year_900s_dst` under `-F dst` (comfort 8602.00 to
  8655.25 h, duct loss 1512.73 to 1518.00 kWh, heating 10314.86 to 10355.83
  kWh, cooling 568.607 to 576.849 kWh). On the 30-day CZ4A ASHP plus HPWH
  coarse-step check the 300 s heat-pump total is `103.5327` kWh and the
  3600 s total is `105.5970` kWh, a `1.9938` percent gap (down from `2.2291`
  percent; annual gap `0.4667` percent). The BESTEST zero-ULP pins refreshed
  by one ULP for Case 600 heating, Case 900 heating, and Case 900 minimum
  zone temperature, with the strict Annex B8 control pins matched; no ASHRAE
  140 band or tolerance changed.

- 2026-12-21: Full-column Woodbury thermal coupling, ideal-capacity input
  netting, and floor-buoyancy late-gain repair. State-dependent airflow
  conductances (infiltration, natural ventilation, and the scheduled-flow
  residual) and the linearized exterior longwave conductance of
  `rad_frac == 0` surfaces ride `ColumnCoupling` records through the
  full-column Woodbury exponential-backward-Euler step (exact DC fixed point,
  first-order dynamic order, pivoted-LU factorization failing closed on
  singular or non-finite records, committed-buffer isolation, and zone-air
  balance closure below `1e-10 W`). `solve_ideal_capacity_for_target` nets
  the current step's non-port environmental zone-column injection (window
  solar, exterior-skin share, and interior ScriptF longwave), the prepare
  build's non-HVAC port input vector (convective, radiant, and shortwave
  contributions less the HVAC categories), and the previous integrate's
  full-column late-arrival delta; floor-buoyancy capacity folds read the
  prepared-plus-late background, and the ideal controller's inclusive cooling
  bound carries a `1e-9 C` round-off slack. `ThermalSnapshot` schema `9` and
  `CHECKPOINT_VERSION` `40` carry the retyped `last_coupling`, optional
  `last_diag_coupling`, the prepare port vector, the late-arrival delta, the
  per-zone `non_port_zone_input_w` environmental share, and the explicit
  three-phase `ThermalInputPhase` (unprepared, prepared, integrated).
  Checkpoints written by v36 and older builds are rejected at load with a
  version-mismatch error and no migration path, and no per-equipment
  checkpoint or Python API changed.

  All twelve golden manifests re-captured cleanly from the combined tree
  with `git_dirty=false` under their own lanes (`-F dst` selects only
  `full_year_900s_dst`): every product digest moves; the eleven dwelling and
  fleet manifests move aggregate metrics, and `resstock_2025_fleet` moves its
  aggregate and homes products without per-home metric rows. Movements
  relative to the base include `consumer_shape_900s` (duct loss 59.0926 to
  36.1670 kWh, comfort 8655.75 to 8655.50 h, unmet 104.25 to 104.50 h),
  `der_pv_battery_900s` (duct loss -1.4259 to -1.5127 kWh),
  `der_pv_battery_ev_900s` (duct loss -2.5422 to -2.7191 kWh),
  `economizer_shoulder_season` (duct loss 42.8283 to 41.8789 kWh),
  `fleet_mixed_offset` (home 0 comfort 123.0 to 163.0 h and unmet 45.0 to
  5.0 h, home 1 comfort 164.0 to 163.0 h and unmet 4.0 to 5.0 h, home 2 duct
  loss 41.9430 to 39.4030 kWh), `fleet_same_offset_300s` (home 0 comfort
  46.7500 to 46.6667 h and unmet 1.2500 to 1.3333 h, home 1 comfort 47.3333
  to 47.4167 h and unmet 0.6667 to 0.5833 h, home 2 comfort 47.2500 to
  47.0833 h and unmet 0.7500 to 0.9167 h), `full_year_900s_dst` under
  `-F dst` (duct loss 1531.3943 to 1517.5066 kWh, comfort 8660.75 to
  8656.75 h, unmet 99.25 to 103.25 h), `full_year_hourly` (duct loss
  1743.9368 to 1687.1841 kWh, comfort 8552.0 to 8568.0 h, unmet 208.0 to
  192.0 h), `leap_year_february_900s` (duct loss 30.5972 to 30.4656 kWh),
  `month_boundary_billing_3600s` (duct loss 153.2807 to 150.6066 kWh), and
  `weather_wrap_900s` (duct loss 46.0861 to 45.7611 kWh). The conditioned
  ResStock coarse-timestep drift measures `+0.1324` percent winter heating
  (3600 s `290.9813` kWh, 300 s `290.5967` kWh) and `+0.8718` percent summer
  cooling (3600 s `176.8975` kWh, 300 s `175.3686` kWh), within the 2 percent
  bound, and the 14-day BESTEST sweeps stay inside the unconditional 5
  percent bound. All ten active BESTEST cases are re-pinned and re-measured
  in `tests/bestest/mod.rs`: Case 600 heating `4765.88` and cooling
  `6271.22` kWh, Case 640 heating energy `2994.21` kWh, Case 650 cooling
  `5352.44` kWh, Case 900 heating `1905.05` and cooling `2744.87` kWh, Case
  920 heating `3896.28` and cooling `2985.79` kWh, Case 950 cooling `958.58`
  kWh, Case 195 heating `3800.19` and cooling `692.36` kWh, Case 395 heating
  `4515.75` and cooling `9.18` kWh, Case 600FF peak `71.67` C and minimum
  `-13.58` C, and Case 900FF peak `45.71` C and minimum `-0.19` C; Cases 195
  and 395 remain structural zero-column-coupling controls, and no ASHRAE 140
  band was widened. The cz4a diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures (49
  of 60 rows move; the last step moves zone 2 temperature -8.2530 to -8.2529
  C and electrical net power 2829.7959 to 2829.7954 W, with the first step
  unchanged). The 13 Rust OCHRE parity fixtures and the rebuilt-release
  Python OCHRE suite pass without tolerance changes. See
  `docs/PHYSICS_DECISIONS.md`, "Zone airflow and exterior longwave
  conductances couple through the full-column Woodbury
  exponential-backward-Euler operator", "The ideal-capacity solve nets the
  current step's environmental and non-HVAC port input vectors", and
  `docs/alignment/DIVERGENCES.md` D-067.

- 2026-12-22: First-law equipment state continuity, live duct sealing, and
  `PortableHeater`. No numeric output, frame, metric, resolved parameter, or
  health value moved. All twelve golden manifests were re-captured cleanly
  (`git_dirty: false`) at commit `02ed3bc9f` with bitwise-identical payloads
  because the defaults tree gained the `[portable_heater]` ZIP row and
  therefore a new provenance digest, and were verified with
  `frame_golden -- compare-all` under both the default lane and
  `-F dst`: `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_900s_dst` (under `-F dst`),
  `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`, and
  `weather_wrap_900s`. `CHECKPOINT_VERSION` stays `40`,
  `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays `9`, and
  `HARESFS\0 ENVELOPE_VERSION` stays `3`; the furnace,
  air-conditioner, and heater per-equipment checkpoints advance to `6`, `9`,
  and `10`, and `PortableHeater` starts at version `1`.
- 2026-12-21: Live equipment spec roster and additive resolved-parameter
  read-back. Gas, electric-resistance, and heat-pump storage water heaters now
  publish the configured `ua_w_per_k` and, when set, `jacket_r_value_m2_k_w`
  in the resolved-parameter read-back (the tank heat-loss values the physics
  already used; numeric outputs, frames, and metrics are unchanged). Live HVAC
  autosizing resets the assembly-reference clone's runtime warm starts to their
  construction-time values before design-day sizing, so a unit added or
  replaced after warmup or stepping matches blueprint assembly bitwise. All
  twelve golden manifests were re-captured cleanly from the final source
  revision with bitwise-identical payloads: `consumer_shape_900s`,
  `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_900s_dst` (under
  `-F dst`), `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`, and
  `weather_wrap_900s`.

- 2026-12-20: Dynamic duct thermal and airflow modeling, direction-aware
  duct-zone exfiltration, corrected static ASHRAE 152 fallback, and supply-only
  ventilation classification. Ducted HVAC equipment now resolves HPXML
  sum-per-duct `area / R_eff` conductance from `<DuctEffectiveRValue>`, keeps
  explicit-zero leakage distinct from absent leakage, and runs a coupled
  zero-allocation duct forward and inverse model over the supply/return plenum,
  airstream, duct zone, outdoor makeup, and general mechanical supply/exhaust
  imbalance when one modeled duct zone has complete geometry and a known
  mechanical direction. A depressurized duct zone receives outdoor makeup; a
  pressurized duct zone receives none (recorded as the intentional divergence
  from the non-conservative EnergyPlus EMS `@Abs(Qducts)` shortcut,
  DIVERGENCES D-066). Static fallback with a modeled duct zone uses
  `ThermalRegainPolicy::AlreadyModeled` (`DSE_no_regain` capped at clamped `DE`
  served, `1 - DE` duct zone, remainder outdoors), removing the double credit
  of duct thermal regain while OCHRE keeps that double credit (DIVERGENCES
  D-065); the static climate-station lookup reads the dwelling's resolved site
  coordinates through `DuctConfig`, `GasFurnace` passes its configured stage
  count plus low-stage capacity and airflow, and `ElectricFurnace` passes its
  configured stage count with high-speed substitution for absent low-stage
  fields. Multi-location ducts warn and fall back to static `Credit` with no
  modeled duct zone. Fixed-stage heating and cooling inverses resolve stage PLF
  bounds and isolate clamp, saturation, and mechanical-crossover breakpoints
  analytically while preserving direct `1.0 - cd * (1.0 - plr)` evaluation when
  no quadratic curve is configured, above-capacity single-airstream requests
  saturate at the reachable delivery peak, and supply-only and CFIS fans
  resolve to the coreless `SupplyFan` type. Dynamic ducted heating declares
  humidity ports on both zones, `duct_infiltration_w` is added as an
  internal-only telemetry channel, and the dead `seasonal_multiplier` helper is
  removed. `CHECKPOINT_VERSION` (`36`), the per-equipment HVAC checkpoint
  versions (`BASEBOARD` `4`, `FURNACE` `5`, `BOILER` `6`, `AC` `8`, `HEATER`
  `9`, `IDEAL_HVAC` `4`), `THERMAL_SNAPSHOT_SCHEMA_VERSION` (`5`),
  `HARESFS\0 ENVELOPE_VERSION` (`3`), `EnvironmentState`, and the Python API
  and stubs are unchanged.

  Ten of the twelve committed golden manifests moved in payload relative to
  `c1e766e54` and all twelve were captured cleanly from `bd44e7225`
  (`git_dirty: false`, identical under default and `-F dst` `compare-all`;
  `fleet_same_offset_300s` and `resstock_2025_fleet` keep bitwise-identical
  payloads with refreshed reachable provenance, where `resstock_2025_fleet`
  aggregates only its no-duct home because the other two homes are degraded
  and excluded by the fleet health policy): `consumer_shape_900s` (heating
  `2417.0894` to `2325.0871 kWh`, cooling `3720.1321` to `3645.9544 kWh`,
  duct loss `-97.6624` to `59.0926 kWh`, gross `12291.6335` to `12351.9780
  kWh`, net `2353.3192` to `2413.6637 kWh`, heating COP `58.5080` to
  `50.4486`, cooling COP `2.4299` to `2.2980`, seasonal EER `8.2911` to
  `7.8412`, comfort `8671.0` to `8655.75 h`, unmet `89.0` to `104.25 h`),
  `der_pv_battery_900s` (cooling `6.4926` to `6.4950 kWh`, duct loss
  `-1.7387` to `-1.4259 kWh`, gross `160.8068` to `160.8537 kWh`, net
  `-45.9953` to `-45.9483 kWh`, cooling COP `2.7174` to `2.6660`, seasonal
  EER `9.2722` to `9.0968`), `der_pv_battery_ev_900s` (heating `7.4537` to
  `7.4515 kWh`, cooling `29.7535` to `29.7252 kWh`, duct loss `-3.9028` to
  `-2.5422 kWh`, gross `234.9200` to `235.0340 kWh`, net `86.1515` to
  `86.2656 kWh`, heating COP `2.3378` to `2.3128`, cooling COP `2.6570` to
  `2.6355`, seasonal EER `9.0662` to `8.9926`, comfort `163.75` to `163.5 h`,
  unmet `4.25` to `4.5 h`), `economizer_shoulder_season` (heating `232.4717`
  to `232.8065 kWh`, cooling `22.6700` to `22.6500 kWh`, duct loss `56.1301`
  to `42.8283 kWh`, gross and net `345.1760` to `345.4151 kWh`, heating COP
  `21.9906` to `21.6374`, cooling COP `1.5777` to `1.5708`, seasonal EER
  `5.3834` to `5.3598`), `fleet_mixed_offset` (home 2 heating `114.3759` to
  `110.0161 kWh`, duct loss `21.9427` to `41.9430 kWh`, gross `237.9157` to
  `238.1291 kWh`, net `181.0032` to `181.2166 kWh`, heating COP `58.5080` to
  `50.7405`), `full_year_hourly` (heating `9338.5727` to `9357.2081 kWh`,
  cooling `785.1599` to `785.8572 kWh`, duct loss `2283.7535` to `1743.9368
  kWh`, gross and net `9332.7577` to `9345.4728 kWh`, heating COP `21.9906`
  to `21.6374`, cooling COP `1.4565` to `1.4446`, seasonal EER `4.9699` to
  `4.9293`), `leap_year_february_900s` (heating `197.6938` to `199.3414 kWh`,
  duct loss `43.8056` to `30.5972 kWh`, gross and net `163.8624` to
  `165.5966 kWh`, heating COP `2.0469` to `2.0277`),
  `month_boundary_billing_3600s` (heating `758.8471` to `760.4191 kWh`, duct
  loss `200.2994` to `153.2807 kWh`, gross and net `361.1697` to `361.8057
  kWh`, heating COP `21.9906` to `21.6374`), `weather_wrap_900s` (heating
  `299.9084` to `300.2523 kWh`, duct loss `66.4546` to `46.0861 kWh`, gross
  and net `235.9341` to `237.8155 kWh`, heating COP `1.7513` to `1.7316`),
  and `full_year_900s_dst` under `-F dst` (heating `10416.5133` to
  `10446.5415 kWh`, cooling `577.2387` to `581.1283 kWh`, duct loss
  `2200.3626` to `1531.3943 kWh`, gross and net `11281.3761` to `11347.8348
  kWh`, heating COP `2.0024` to `1.9826`, cooling COP `2.6960` to `2.6696`,
  seasonal EER `9.1990` to `9.1089`, comfort `8665.5` to `8660.75 h`, unmet
  `94.5` to `99.25 h`).

  All 13 Rust OCHRE parity fixtures pass: `resstock_bldg0112631_24h` recorded
  HVAC energy moves `57.1752` to `55.3275 kWh` (two-sided 2 percent lock
  against the unchanged OCHRE side; peak HVAC power `0.9207 kW` and water
  heating `13.3640 kWh` unchanged), and `cz4a_ashp_hpwh_active` unconditioned
  attic MAE moves `1.251` to `1.541979 C` under a two-sided 2 percent
  `RecordedAbsoluteMae` lock. In the Python OCHRE suite (62 passed, 10 strict
  xfails across `-m ochre`), the 24 h HARES heating record moves `21.8109` to
  `22.0459 kWh` and total `43.2183` to `43.4534 kWh` (water heating `11.3668
  kWh` unchanged), and the 48 h trace moves `20.4142` to `20.6495 kWh`
  heating, `2.1927` to `2.1901 C` worst 6 h, `0.4461` to `0.4450 C` mean,
  `1.0684` to `1.0564 C` overnight worst, and `0.4235` to `0.4232 C`
  overnight mean. The `cz4a_ashp_hpwh` diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) keeps its
  pre-HVAC initial steps (`17.9895 C` zone 1, `-4.0088 C` zone 2) and moves
  last-step `electrical_net_w` `2810.4949` to `2829.7959 W`. See
  `docs/PHYSICS_DECISIONS.md` "Dynamic ducts resolve the return plenum,
  airstream, duct zone, and mechanical imbalance" and "Duct distribution uses
  four ordered tiers with a corrected static ASHRAE 152 fallback", and
  `docs/alignment/DIVERGENCES.md` D-065 and D-066.

- 2026-12-20: terrain- and height-corrected dynamic DOE-2 exterior convection,
  safeguarded-Newton exterior-skin balance, and full-column infiltration
  coupling. Outdoor opaque surfaces now evaluate live DOE-2 convection per step
  (MoWITT forced windward/horizontal and leeward correlations with the surface
  local wind factor and EnergyPlus's inclusive 90.001 degree windward-incidence
  boundary, dynamic TARP buoyancy from signed `cos(tilt)` and live
  surface-to-air difference via pinned deterministic `libm::cbrt`, and the
  roughness multiplier) on top of a static baseline film derived from the site
  terrain class, each surface's OpenStudio-HPXML/EnergyPlus centroid height,
  and terrain/height-corrected annual-average local wind. Eliminated-skin
  surfaces solve the exact solar, longwave, and convection balance in the
  signed cube-root coordinate with the allocation-free
  `safeguarded_newton_with_stats_early_certification` companion
  (`[-100, 200] C`, `1e-10 K`, `max_iter = 128`) and zero matrix rebuilds or
  hot-loop allocations; eliminated-skin damping above the 0.15 dimensionless
  feedback-gain threshold (evaluated in `build_coupling` against the active
  flow model's `B_eff`) enters the semi-implicit diagonal as a
  zero-at-fixed-point coupling so steady injection is unchanged while high-wind
  light nodes stay linearly stable; direct-node surfaces inject the live
  convection delta explicitly (with exact-bit memoization on `(t_ext, t_sky,
  wind_speed, wind_dir, t_node)`). Per-step infiltration heat transfer spreads
  over the full zone-input `B_eff` column (the zone-air row keeps the
  semi-implicit diagonal; every other coupled state receives the explicit
  zero-damping input-column forcing), removing the `O(dt)` steady-state bias on
  small-capacitance zones (`54.4574295 C` at 600 s vs `54.4574296 C` at 3600 s
  against the `54.457429 C` independent EnergyPlus/ASHRAE attic balance). HVAC
  cold-start thermostat seeding in `HvacEquipment::init` is gated by equipment
  axis. Window Step-1 decomposition, sky-temperature estimation, exterior LWR
  emissivity 0.9, and the checkpoint, snapshot, and fleet envelope formats
  (`36`, `5`, `3`) are unchanged.

  All 12 committed golden manifests moved relative to `dd5cd4c8a` and were
  re-captured cleanly from a clean committed checkout at `59c7892db` (`git_dirty:
  false`, identical under default and `-F dst` `compare-all`):
  `consumer_shape_900s` (gross `12153.7531` to `12291.6335 kWh`, net
  `2215.4388` to `2353.3192 kWh`, cooling COP `2.3863` to `2.4299`, comfort
  `8680.5` to `8671.0 h`, unmet `79.5` to `89.0 h`), `der_pv_battery_900s`
  (gross `159.3671` to `160.8068 kWh`, net `-47.4350` to `-45.9953 kWh`,
  cooling COP `2.7619` to `2.7174`, comfort `161.75` to `163.75 h`, unmet
  `6.25` to `4.25 h`), `der_pv_battery_ev_900s` (gross `231.6014` to `234.9200
  kWh`, net `82.8329` to `86.1515 kWh`, cooling COP `2.6911` to `2.6570`,
  comfort `162.0` to `163.75 h`, unmet `6.0` to `4.25 h`),
  `economizer_shoulder_season` (gross and net `344.8993` to `345.1760 kWh`,
  cooling COP `1.5583` to `1.5777`), `fleet_mixed_offset` (home net energy
  `136.6448` to `138.2294` home 0, `188.3425` to `186.2785` home 1 with heating
  COP `1.7717` to `1.7313`, `180.5667` to `181.0032` home 2),
  `fleet_same_offset_300s` (home net energy `36.6002` to `38.3815`, `47.4467`
  to `48.4733`, and `39.7078` to `41.5391 kWh`), `full_year_900s_dst` under
  `-F dst` (gross `11097.4653` to `11281.3761 kWh`, cooling COP `2.6820` to
  `2.6960`, heating COP `2.0020` to `2.0024`, comfort `8677.0` to `8665.5 h`,
  unmet `83.0` to `94.5 h`), `full_year_hourly` (gross `9233.0695` to
  `9332.7577 kWh`, cooling COP `1.3234` to `1.4565`, comfort `8552.0` and unmet
  `208.0 h` unchanged), `leap_year_february_900s` (gross and net `162.5965` to
  `163.8624 kWh`, heating COP `2.0490` to `2.0469`),
  `month_boundary_billing_3600s` (gross and net `357.5529` to `361.1697 kWh`),
  `resstock_2025_fleet` (moved its 8 aggregate product columns), and
  `weather_wrap_900s` (gross and net `229.3746` to `235.9341 kWh`, heating COP
  `1.7487` to `1.7513`).

  All 10 active BESTEST cases are re-pinned exactly in `tests/bestest/mod.rs`
  with measured physical attribution; ASHRAE 140 Annex B8 bands are unchanged
  and out-of-band metrics carry measured drift baselines (`195` heating
  `3806.9`, `395` heating `4521.7`, `600` heating `4862.9`, `640` heating
  energy `3104.3`, `900` heating `1937.7`, `920` heating `4001.1`, `950`
  cooling `784.7`, `600FF` peak `72.52`, `900FF` min `-0.267`; `650` cooling,
  `900` cooling, and `900FF` peak are in band). All 13 Rust parity fixtures
  pass: `cz4a_ashp_hpwh_active` unconditioned attic residual moves `1.017` to
  `1.251 C` inside its `1.4 C` measured-residual band, and
  `resstock_bldg0112631_24h` recorded HVAC actual moves `59.2372` to `57.1752
  kWh` with peak HVAC power `0.9210` to `0.9207 kW` and water heating
  unchanged. `tests/conditioned_oracle.rs` no longer gates on OCHRE attic MAE
  (diagnostic warm-season MAE is `3.73 C` in spring and `4.57 C` in summer
  against OCHRE's frozen `0.067285 m^2*K/W` roof film); it enforces ideal-mode
  comfort-band and setpoint tracking, dynamic-mode setpoint telemetry, seasonal
  HVAC activation, and physical attic coupling invariants, while
  `attic_steady_state_matches_energyplus_surface_and_zone_balances` pins the
  attic equations against an independent EnergyPlus/ASHRAE balance and
  `beopt_attic_roofs_wire_suburban_centroid_wind_and_roughness` pins the real
  HPXML roof wiring. Python OCHRE parity passes (62 passed, 10 strict xfails
  across `-m ochre`): the 24 h HARES heating record moves `22.8496` to
  `21.8109 kWh` and total `44.2570` to `43.2183 kWh` (water heating `11.3668
  kWh` unchanged), and the 48 h thermal trace moves `22.4363` to `20.4142 kWh`
  heating, `2.1654` to `2.1927 C` worst-6 h, `0.4102` to `0.4461 C` mean,
  `1.0704` to `1.0684 C` overnight worst, and `0.4112` to `0.4235 C` overnight
  mean. The cz4a diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures
  (`17.9886` to `17.9895 C` zone 1, `-4.0977` to `-4.0088 C` zone 2,
  `-10145.9` to `-10195.6 W` opaque solar plus longwave, last step
  `electrical_net_w` `2820.0071` to `2810.4949 W`). The paired release
  benchmark against `dd5cd4c8a` (three interleaved rounds, median head/base
  ratios) measures `thermal_step/full_step_6_surfaces_15min` `1.1528`
  (`406.9` to `469.1 ns`), `prepare_solve_integrate/six_surfaces_15min`
  `1.1629` (`406.6` to `471.0 ns`),
  `window_distribution/four_window_zone_15min` `0.9900` (`452.4` to `447.0
  ns`), `single_building/30_day` `1.1289` (`388.6` to `435.8 ms`), and
  `single_building/1_year` `1.1380` (`4.332` to `4.926 s`), all within the 20
  percent release ceiling. See `docs/PHYSICS_DECISIONS.md`, "Terrain- and
  height-corrected dynamic DOE-2 exterior convection with a certified skin
  solve" and "Infiltration coupling spreads over the full input column", and
  `docs/alignment/DIVERGENCES.md` D-064.

- 2026-12-19: Room AC partial-fraction cooling, residual 10 C condensation,
  and class-wide cooling ideal-capacity inversion. A virtual cooling residual
  now condenses against a 10 C supply-air state (`hvac.rb:1445-1464`,
  `HVAC::SmallTempDiff` 1e-5 K), writing the matching moisture mass flow to
  the zone humidity port when a matching declared humidity accumulator is
  present so both `HumiditySolver` branches conserve moisture exactly;
  heating residuals remain sensible-only. `ControlSignal::IdealCapacity`
  stays signed post-DSE served-zone net sensible watts, and all six DX cooling
  classes plus `IdealHvac` invert it piecewise-analytically across
  single-speed cycling, variable-speed ideal (exact bracket root of
  `N(f) = request` with `T = b(f)`), and discrete multi-stage ideal modes
  using the cubic blower affinity law and the post-economizer compressor
  runtime fraction; `IdealHvac` applies the same `shr - rated_eir *
  fan_power_ratio` inversion in `step_inner` for ideal-capacity cooling, and
  its `THERMAL_OUTPUT_W` is fan-inclusive (`coil_w + fan_heat_w`). `IdealHvac`
  checkpoints persist the source step's delivered capacity, fan heat,
  operating mode, and runtime ideal-capacity mode, so restore reproduces both
  ideal and curve-corrected non-ideal delivery. Room AC no longer adds a
  phantom separate blower draw by default: absent
  `RoomAcConfig.fan_power_w_per_m3_s` now initializes to `0.0`, while an
  explicit validated SI override remains available. `CHECKPOINT_VERSION` stays
  `36`, `AC_CHECKPOINT_VERSION` stays `7`,
  `IDEAL_HVAC_CHECKPOINT_VERSION` advances from `2` to `3` because restored
  cooling requests switched from gross coil capacity to target-filtered
  net-sensible served-zone demand and checkpoints now carry the source step's
  delivered output and mode, `DefaultsDigest` is unchanged, and the Python API
  and stubs are unchanged. Standalone `PermanentSpa` resolution
  fails closed on simultaneous `AttachedToPool` and direct loads, rejects
  any unresolvable declared pump or heater load, and reports direct-load
  failures with the direct-load path.

  Eight golden manifests re-captured cleanly with `git_dirty=false`:
  `consumer_shape_900s` (cooling 3299.0977 to 3326.9990 kWh, gross
  12140.6761 to 12153.7531 kWh, cooling COP 2.3887 to 2.3863, seasonal EER
  8.1505 to 8.1423),
  `der_pv_battery_900s` (cooling 2.5873 to 2.5985 kWh, gross 159.3634 to
  159.3671 kWh, cooling COP 2.7608 to 2.7619, seasonal EER 9.4203 to 9.4241),
  `der_pv_battery_ev_900s` (cooling 20.1643 to 20.4241 kWh, heating 8.0734
  to 8.0806 kWh, gross 231.4868 to 231.6014 kWh, cooling COP 2.6959 to
  2.6911, seasonal EER 9.1989 to 9.1823),
  `economizer_shoulder_season` (cooling 21.8329 to 22.3350 kWh, heating
  226.4815 to 226.7326 kWh, gross 344.8185 to 344.8993 kWh, cooling COP
  1.5306 to 1.5583, seasonal EER 5.2225 to 5.3173),
  `fleet_same_offset_300s` (home 0 cooling 3.9120 to 4.3523 kWh, gross
  36.5633 to 36.6002 kWh, cooling COP 1.6636 to 1.8226; home 1 cooling
  21.8445 to 23.1121 kWh, gross 47.8327 to 47.4467 kWh, cooling COP 1.5897
  to 1.7306; home 2 cooling 8.6778 to 10.1748 kWh, gross 39.3725 to 39.7078
  kWh, cooling COP 1.5741 to 1.7400; heating rises slightly on all three),
  `full_year_900s_dst` under `-F dst` (heating 10163.8604 to 10168.6002
  kWh, cooling 411.7567 to 422.0161 kWh, gross 11090.5451 to 11097.4653
  kWh, cooling COP 2.6868 to 2.6820, comfort 8671.5 to 8677.0 h, unmet
  88.5 to 83.0 h), `full_year_hourly` (cooling 624.3959 to 642.0140 kWh,
  heating 8336.6529 to 8337.5601 kWh, duct loss 2056.3924 to 2052.5664
  kWh, gross 9225.1502 to 9233.0695 kWh, cooling COP 1.3079 to 1.3234,
  seasonal EER 4.4629 to 4.5156, comfort 8441.0 to 8552.0 h, unmet 319.0 to
  208.0 h), and `resstock_2025_fleet` (aggregate `Room AC Electric Power
  (kW)`, `HVAC Cooling End Use Electric Power (kW)`, `Temperature - Indoor
  (C)`, `Unmet HVAC Load (C)`, `Total Electric Power (kW)`, `Total Reactive
  Power (kVAR)`, and the coupled water-heating columns re-capture; the
  `Time`, weather, and other end-use columns stay bitwise identical). The
  four zero-cooling manifests (`fleet_mixed_offset`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`, and
  `weather_wrap_900s`) stay bitwise identical in the default `compare-all`
  run; `-F dst` selects only `full_year_900s_dst`, which re-captures as
  listed above.
  On the OCHRE parity corpus all 13 Rust fixtures and the Python 48 h trace
  pass unchanged, and the Rust `whole_step_allocation` test reports zero
  hot-step allocations. See `docs/PHYSICS_DECISIONS.md`, "Cooling
  ideal-capacity inversion closes net sensible demand across every DX
  class" and "Room AC nameplate ratings include the fans, so the separate
  blower defaults to zero", and `docs/alignment/DIVERGENCES.md` D-035,
  D-036, D-060, D-061, and D-062.

- 2026-12-18: Unified air-source heat pump defrost physics and the HPXML
  timed reverse-cycle defrost policy. Reverse-cycle defrost evaluates one
  shared EIR modifier for both `Timed` and `OnDemand`: `defrost_eir_coeffs:
  None` uses the OpenStudio-HPXML `Defrosteir` scalar `0.1528` (never `1.0`),
  supplied coefficients evaluate as a standard `Curve:Biquadratic` in
  `(wb, db)` with `15.555 C` floors and the `c4*db^2 + c5*wb*db` ordering,
  and wet-bulb solves run only for wet-bulb-dependent curves (including
  continuing discrete events above the activation threshold). The `OnDemand`
  continuous power multiplier follows the EnergyPlus pre-defrost basis
  `0.954 * (1 - time_fraction)`, and a single mode-independent
  `defrost_power_multiplier` applies to ideal and non-ideal commit and preview
  paths (`0.954` for discrete `OnDemand`, unclamped
  `power_multiplier / (1 - time_fraction)` for discrete `Timed`, `1.0` for
  `Disabled`), while discrete `Timed` accumulating capacity keeps the physical
  `(capacity_multiplier / (1 - time_fraction)).clamp(0.0, 1.0)` ceiling (never
  engaging for `time_fraction <= 0.091`, including `0.058_333`, and bounding
  discrete average capacity at `1 - time_fraction` in dry air at elevated
  `time_fraction`). `DefrostConfig::validate` rejects negative or non-finite
  `defrost_power_w`. `DEFAULT_DEFROST_TIME_FRACTION` is `0.058_333` (EnergyPlus
  and OpenStudio IDD default; OpenStudio `v3.9.0` single-speed IDFs emit
  `0.166667` and can be matched by an explicit override). HPXML
  `<DefrostModelType>` parses fail-closed: absent or `standard` resolves
  `air-to-air` and `mini-split` heat pumps to `Timed + ReverseCycle +
  0.058_333` with `defrost_eir_coeffs: None`, `advanced` fails closed on
  air-source heat pumps (`air-to-air` and `mini-split`) naming
  the XML path, `heat pump`, and system id, ground- and water-source heat
  pumps stay at `DefrostConfig::default()` (`OnDemand`, for which runtime
  construction supplies `Disabled` while preserving explicit non-`OnDemand`
  overrides such as `Timed`), and typed `DefrostConfig::default()` stays
  `OnDemand`. Four golden manifests re-captured cleanly with `git_dirty=false`:
  `fleet_mixed_offset` (home 1 gross 189.14 to 188.34 kWh, heating COP 1.736
  to 1.772), `leap_year_february_900s` (gross 162.85 to 162.60 kWh, heating
  COP 2.044 to 2.049), `weather_wrap_900s` (gross 232.38 to 229.37 kWh,
  heating COP 1.713 to 1.749), and `full_year_900s_dst` under `-F dst` (gross
  11159.10 to 11090.55 kWh, heating COP 1.976 to 2.002). The other eight
  manifests (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_same_offset_300s`, `full_year_hourly`,
  `month_boundary_billing_3600s`, and `resstock_2025_fleet`) stay bitwise
  identical. On the OCHRE parity runs the 24 h HARES heating record moves
  24.3788 to 22.8496 kWh and total 45.7862 to 44.2570 kWh, and the 48 h
  thermal-trace HARES heating record moves 23.3257 to 22.4363 kWh (the OCHRE
  sides are unchanged); all 13 Rust parity fixtures pass without a band
  change. The cz4a per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same physics: zone 1 temperature moves by up to 0.0315 C, zone 1
  thermal gain rises by up to 829.9 W at step 7, and net electrical draw falls
  by up to 623.1 W at step 8. `CHECKPOINT_VERSION` stays `36`,
  `HEATER_CHECKPOINT_VERSION` stays
  `8`, `AC_CHECKPOINT_VERSION` stays `7`, no telemetry key is added, and the
  steady-state step remains allocation-free. See
  `docs/PHYSICS_DECISIONS.md`, "Unified defrost physics and the HPXML timed
  reverse-cycle policy", and `docs/alignment/DIVERGENCES.md` D-053.

- 2026-12-18: OpenStudio-HPXML v1.9 combined standard `AirFilm` stripping
  for declared HPXML `AssemblyEffectiveRValue` boundaries, and `FallbackR`
  material-R stripping. LUT row selection and layer scaling now use the
  boundary's single-source combined standard `AirFilm` sum (keyed by
  boundary type, tilt, `FloorOrCeiling`, and exterior adjacency) instead of
  the legacy two-constant 0.1585 / 0.2642 m²·K/W convention, and
  `RCPath::FallbackR` strips that same standard sum
  (`fallback_r = declared - standard_films`). A `NominalRValue` layer sum
  remains material-only during row selection, with no film adjustment and
  no additional golden movement. A non-finite declared R
  fails closed naming the boundary and value; a non-positive remainder
  fails closed with an error that also names the film sum. Usable explicit
  material layers, fenestration Step 1, ISO 13370 slabs, and typed
  foundation walls are unchanged. All 12 committed golden manifests were
  re-captured against `11f7344a2` with `git_dirty: false`; every manifest
  moved, with no unchanged golden:
  `consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`. Representative
  movements: `full_year_hourly` heating `8340.5386` to `8336.6529 kWh`,
  cooling `624.7902` to `624.3959 kWh`, opaque conduction `-3269.4690` to
  `-3266.6695 kWh`, and gross consumption `9225.4731` to `9225.1502 kWh`;
  `full_year_900s_dst` heating `10173.1431` to `10160.3584 kWh`, cooling
  `422.6149` to `411.7567 kWh`, gross consumption `11165.6299` to
  `11159.1019 kWh`, cooling COP `2.6779` to `2.6868`, comfort hours
  `8674.5` to `8671.5`, and unmet load hours `85.5` to `88.5`;
  `consumer_shape_900s` heating `2245.4728` to `2352.2412 kWh`, cooling
  `3358.0484` to `3299.0977 kWh`, gross consumption `12158.8139` to
  `12140.6761 kWh`, comfort hours `8670.0` to `8680.5`, and
  unmet load hours `90.0` to `79.5`; `fleet_mixed_offset` heating `925.5424`
  to `924.5449` (home 0), `69.0156` to `69.2354` (home 1), and `84.5400` to
  `88.8350 kWh` (home 2); `fleet_same_offset_300s` heating on all three homes
  `49.2433` to `49.1648`, `43.0216` to `42.9610`, and `38.0917` to
  `38.0261 kWh`; `economizer_shoulder_season` heating `226.5990` to
  `226.4815 kWh` and cooling `21.8243` to `21.8329 kWh`;
  `der_pv_battery_900s` cooling `2.5876` to `2.5873 kWh`;
  `der_pv_battery_ev_900s` heating `8.0770` to `8.0734 kWh` and cooling
  `20.1884` to `20.1643 kWh`; `leap_year_february_900s` heating
  `195.3672` to `195.2981 kWh`; `month_boundary_billing_3600s` heating
  `679.6496` to `679.3453 kWh`; `weather_wrap_900s` heating `287.7305`
  to `287.6099 kWh` and gross consumption `232.4428` to `232.3767 kWh`;
  and `resstock_2025_fleet` moved its aggregate product columns (indoor
  temperature, electric and reactive power, cooling, water heating, and
  unmet load). All 13 Rust parity fixtures pass their 70 derived checks with
  no tolerance or reference change (the `resstock_bldg0112631_24h` recorded
  checks stay within their unchanged 2% records: `59.2372` to `59.3380 kWh`
  HVAC energy, `13.3640` to `13.5399 kWh` annual water-heater energy, and
  peak HVAC power `0.9210 kW` unchanged), and Python OCHRE parity passes with
  62 passed and the 10 existing declared xfails (24 h HARES heating `24.3841`
  to `24.3788 kWh` and total `45.7915` to `45.7862 kWh`, water heating
  `11.3668` unchanged, all within the 2% records). All 10 active BESTEST
  cases are 0-ULP bitwise unchanged and pinned in `tests/bestest/mod.rs`;
  `CHECKPOINT_VERSION` stays at `36`.
  The `cz4a_ashp_hpwh` pinned diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same cause: all 60 data rows move (first step `zone1_temp_c`
  `17.9885` to `17.9886`, `zone2_temp_c` `-4.0957` to `-4.0977`,
  `opaque_solar_lwr_w` `-10145.5` to `-10145.9 W`; last step
  `electrical_net_w` `3194.8876` to `3194.0698 W`).
  See `docs/PHYSICS_DECISIONS.md`, "The standard AirFilm table is the
  single source for declared assembly R stripping", and
  `docs/alignment/DIVERGENCES.md` D-059.

- 2026-12-18: ceiling fan climate cooling-month duty scaling and HPXML
  resolver corrections, plus HPXML PV defaults and the `pv_watts` inverter
  model. Ceiling fan annual energy now resolves `<LabelEnergyUse>` ahead of
  `<Airflow><Efficiency>` (42.6 W default), defaults an omitted `<Count>` to
  raw `NumberofBedrooms + 1.0`, emits zero energy when `NumberofResidents`
  is zero, and omits an absent `month_multipliers` array. Dwelling assembly
  derives the twelve-month strict `> 63.0 F` cooling mask from full-year
  weather and scales the ceiling fan once by the unweighted
  `sum(months) / 12.0` duty factor across the CSV column, HPXML profile, and
  default profile tiers without mutating shared defaults; missing full-year
  monthly averages fail closed for a climate-dependent fan, while an
  explicit `max_electric_power_w` stays authoritative. HPXML PV systems now
  resolve roof or omitted location to `RoofMounted` (NOCT 49 C) and ground or
  other to `OpenRack` (NOCT 45 C), enable De Soto `Physical` IAM (`n = 1.526`
  for Standard, ThinFilm, or omitted, `n = 1.3` for Premium), and emit the
  NREL PVWatts part-load inverter with 1.10 DC:AC for efficiencies at or
  below 0.995, falling back to flat scalar efficiency with a structured
  warning above 0.995. Direct `PvConfig`, `DcPvConfig`, and Python `PV(...)`
  defaults are unchanged, and `CHECKPOINT_VERSION` stays at `36`. See
  `docs/PHYSICS_DECISIONS.md`, "Ceiling fans follow the OpenStudio-HPXML
  cooling-month duty rule" and "HPXML PV systems resolve to roof or ground
  NOCT, physical IAM, and the PVWatts part-load inverter", and
  `docs/alignment/DIVERGENCES.md` D-057 and D-058.

  Five moved manifests re-capture against `7d8c68b5a` with `git_dirty: false`.
  `consumer_shape_900s`: PV generation moves 10492.8616 to 9938.3143 kWh
  (`-554.5473 kWh`), net energy 1665.9524 to 2220.4996 kWh, peak export
  4.8326 to 4.7676 kW, and renewable fraction 0.8630 to 0.8174.
  `der_pv_battery_900s`: PV generation 214.8801 to 206.8020 kWh, net energy
  -55.6711 to -47.4386 kWh, net battery end-use energy (positive net charging,
  `total_energy_kwh.per_end_use.battery`) 2.4544 to 2.6089 kWh, round-trip
  efficiency 0.94984 to 0.94855, and peak export 3.5693 to 3.4602 kW.
  `der_pv_battery_ev_900s`: PV generation 155.0391 to 148.7685 kWh, net energy
  76.3125 to 82.7286 kWh, net battery end-use energy 2.4677 to 2.6132 kWh, and
  round-trip efficiency 0.93348 to 0.93257.
  `fleet_mixed_offset`: home 0 ceiling fan 2.5193 to 0.8398 kWh, gross
  consumption 138.3199 to 136.6543 kWh, and heating 8.8039 to 8.8178 kWh;
  home 1 ceiling fan 2.4260 to 1.0109 kWh, gross consumption 189.9632 to
  189.0304 kWh, ceiling fan peak 0.02083 to 0.00868 kW, comfort hours 164 to
  165, and unmet load hours 4 to 3; home 2 PV generation 63.7838 to 56.9125
  kWh and net energy 173.6220 to 180.4933 kWh. `fleet_same_offset_300s`:
  ceiling fan moves 0.7384 to 0.3692, 0.3077, and 0.1231 kWh on homes 0, 1,
  and 2, with gross consumption 36.9501 to 36.5652, 48.3172 to 47.8446, and
  40.0369 to 39.3769 kWh plus second-order heating, cooling, and peak
  movement. The other seven manifests, `economizer_shoulder_season`,
  `full_year_900s_dst`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet` (whose affected home's
  pre-existing attic-geometry warning marks it degraded and excludes the whole
  home from the aggregate fold), and `weather_wrap_900s`, stay 0-ULP unchanged
  in their `frame_golden compare-all` runs: the six default-feature manifests
  under the default build and `full_year_900s_dst` under `-F dst`.
  All 13 Rust OCHRE parity fixtures and the Python OCHRE parity suite pass
  with zero regressions and no tolerance widening.

- 2026-12-18: air-source heat pump crankcase heater ownership and thresholds,
  and the HVAC blower cubic affinity law with shared design airflow. Paired
  and heating-only ASHP/MSHP crankcase heating now bills on the heating end
  use at the EnergyPlus/OpenStudio-HPXML thresholds (ASHP 50 W at 10.0 C,
  MSHP 15 W at 0.0 C) with an overlap-only `compressor_pair_id` companion
  interlock, cooling-only air-source heat pumps keep crankcase heating on
  the cooling end use, standalone central AC keeps 50 W with 12.8 C direct
  and 12.78 C HPXML thresholds, room AC defaults to 0 W, and GSHP/WSHP
  disable and reject explicit positive
  crankcase watts. Direct Python `ASHPCooler`/`MSHPCooler` construction
  defaults `crankcase_heater_w` to 0 W because a directly constructed cooler
  cannot know whether a paired heating-side heater owns the load; cooling-only
  direct configs enable crankcase draw explicitly with `crankcase_heater_w`
  (for example via typed equipment config or dwelling equipment overrides),
  while HPXML cooling-only resolution supplies the explicit default watts.
  Forced-air blowers now follow the cubic affinity law
  `(q / q_design)^2 * fan_power_w_per_m3_s * q` with a 0-ULP design-point
  short-circuit, one shared `Q_design = max(Q_heat_max, Q_cool_max)` per air
  handler resolved after autosizing and overrides from explicit heat-pump
  system IDs, programmatic `compressor_pair_id` values, or furnace plus
  central-AC `DistributionSystem/@idref` pairs, ER-only full primary heating
  design airflow, a linear incremental economizer damper penalty, and cubic
  coil entering-air shaft heat.
  `CHECKPOINT_VERSION` stays at `36`, `PINNED_SCHEMA_SHA256` and every
  per-equipment checkpoint version are unchanged, and the transient
  crankcase and companion runtime fractions reset on restore. Nine golden
  manifests re-captured cleanly with `git_dirty=false`:
  `consumer_shape_900s` (gross 12201.12 to 12158.81 kWh, heating COP 27.85
  to 58.51), `der_pv_battery_900s` (gross 159.29 to 159.21 kWh, cooling COP
  2.542 to 2.761, peak cooling 1.595 to 1.493 kW; the standalone central AC
  moves from cubic part-load fan power), `der_pv_battery_ev_900s` (gross
  231.49 to 231.35 kWh, heating COP 2.278 to 2.339, cooling COP 2.683 to
  2.696), `economizer_shoulder_season` (gross 345.24 to 344.70 kWh, cooling
  COP 1.479 to 1.543; the post-economizer compressor RTF and blower
  affinity fixes re-captured it again to gross 344.70 to 344.82 kWh,
  cooling COP 1.543 to 1.530, cooling seasonal EER 5.265 to 5.221, and
  cooling end use 14.145 to 14.264 kWh while the other eight stay
  identical), `fleet_mixed_offset` (home 1 gross 193.25 to 189.96
  kWh and heating COP 1.941 to 1.730; home 2 gross 239.00 to 237.41 kWh and
  heating COP 27.85 to 58.51; home 0 unchanged), `full_year_hourly` (gross
  9244.21 to 9225.47 kWh, cooling COP 1.254 to 1.308, comfort hours 8427 to
  8441), `leap_year_february_900s` (gross 167.39 to 162.88 kWh, heating COP
  2.043 to 2.044), `weather_wrap_900s` (gross 239.59 to 232.44 kWh, heating
  COP 1.693 to 1.713), and `full_year_900s_dst` under `-F dst` (gross
  11413.99 to 11165.63 kWh, heating COP 1.975 to 1.977, cooling COP 1.046
  to 2.678). The three unaffected manifests (`fleet_same_offset_300s`,
  `month_boundary_billing_3600s`, and `resstock_2025_fleet`) stay bitwise
  identical. On the OCHRE parity runs the 1 h cooling end-use moves 0.025
  to 0.0 kWh and total 0.402 to 0.377 kWh, the 24 h cooling end-use moves
  0.950 to 0.0 kWh, heating 24.477 to 24.384 kWh, and total 46.834 to
  45.791 kWh; the Rust `resstock_bldg0112631_24h` recorded actual peak HVAC
  power moves 1.0702 to 0.9210 kW and actual HVAC energy 59.3228 to
  59.2372 kWh, and the other twelve Rust parity fixtures pass within their
  bands. The cz4a diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same physics: zone 1 temperature moves by up to 0.016 C and the
  largest heating-step sensible gain falls by 293.3 W as part-load blower
  heat falls; the 1 h ASHP alignment timing center moves from step 35 to
  31 for the same reason. See `docs/PHYSICS_DECISIONS.md`, "Air-source heat
  pump crankcase heating is owned by the heating side with an overlap-only
  companion interlock" and "HVAC blower electric power follows the cubic
  affinity law with one shared design airflow", and
  `docs/alignment/DIVERGENCES.md` D-055 and D-056.

- 2026-12-18: Runtime multipliers for loads, DHW draws, occupancy, and
  operable windows. `ControlSignal::UsageMultiplier` (appended as the last
  signal variant), `Dwelling` occupancy multiplier, and the operable-window
  open-fraction override are persistent latched state with default `1.0`/
  `None`, so every default-multiplier run keeps bitwise 0-ULP parity with all
  twelve `frame_golden` manifests and the sixty-four OCHRE parity checks.
  Checkpoint schema version moves from `35` to `36` (re-pinning the schema
  digest and fuzz corpus), the thermal snapshot schema from `4` to `5`, the
  `HARESFS\0` fleet envelope from `2` to `3`, and the seven equipment
  checkpoint versions by one each (`ScheduledLoad` 2 to 3, `EventBasedLoad` /
  `WetAppliance` 4 to 5, `HeatPumpWH` 6 to 7, `ResistanceWH` / `GasWH` /
  `TanklessWH` 3 to 4, `IndirectTank` 2 to 3; `StratifiedTank` stays at 1).
  `ActionPlan` adds the five reserved `@` targets and `NAT_VENT_RELEASE`,
  and the Gym action vocabulary adds the multiplier and operable-window
  fields with release-enabled operable-window bounds. See
  [docs/PHYSICS_DECISIONS.md](PHYSICS_DECISIONS.md).

- 2026-12-18: discrete multi-stage DX ideal-mode staging and top-stage
  rated reporting. Cooling and heating units with `TwoSpeedSetpoint`,
  `TwoSpeedTime`, `TwoSpeedAlternating`, or `MultiSpeedInterpolated` now
  stage across the curve-corrected capacity ladder in ideal mode instead
  of locking at Stage 0: mid-bracket steps blend adjacent stage capacity,
  capacity-weighted EIR and SHR, and full-on fan power extensively with
  `PLR = PLF = RTF = 1.0`; heating brackets against the post-defrost
  ladder with pre-defrost fallback, nets a continuous resistive defrost
  element before sizing the coil, and, when the compressor is available,
  sizes emergency resistance against available heat at the selected
  operating point. Startup degradation, external curtailment, or compressor
  unavailability can require backup below the nameplate top-stage ceiling.
  Non-mini-split heater initialization now honors an explicit
  `speed_control_mode`. `Dwelling.resolved_model()["equipment"]` and
  `DwellingBlueprint.validate()` now report the stage ladder's full-load
  top stage for `rated_capacity_w` and `rated_eir` instead of Stage 0;
  single-speed units are unchanged. For a heat-pump cooler with no scalar
  cooling EIR, the top-stage fallback also supplies the SEER-derived PLF
  cycling coefficient used by `MultiSpeedInterpolated` fine-cycling
  operation. Global `CHECKPOINT_VERSION` stays at `35` and
  `AC_CHECKPOINT_VERSION` stays at `7`, while `HEATER_CHECKPOINT_VERSION`
  bumps from `7` to `8` to persist `plf_state` on `HeaterState`. No
  golden manifest re-captures and no
  OCHRE parity record moves: no committed golden or parity fixture carries
  multi-stage DX. See `docs/PHYSICS_DECISIONS.md`, "Discrete multi-stage
  DX staging in ideal mode and full-load top-stage reporting", and
  `docs/alignment/DIVERGENCES.md` D-054.

- 2026-12-18: Electrical service panel ampacity, instantaneous panel
  headroom and live panel upgrades. HPXML `<ElectricPanels><ElectricPanel>`
  ampacity resolves onto the dwelling's live service, and
  `panel_headroom_w` / `panel_headroom_va` join `Telemetry` and
  `ObservationPlan` without adding any default `hares-output` report
  column. `CHECKPOINT_VERSION` moves from `34` to `35` so the live service
  survives checkpoint resume and `SteppableFleet` snapshot restore. See
  [docs/PHYSICS_DECISIONS.md](PHYSICS_DECISIONS.md).

- 2026-12-17: ASHP ideal-mode defrost derate and the unified
  `<HeatingCapacityRetention>` 47 F capacity pivot. The ideal-mode
  compressor now applies the frost capacity derate before clamping its
  request and before evaluating the emergency-resistance demand, so a
  frost-shortened compressor calls for backup and the residual subtracts
  the post-defrost capacity and blower heat; the ideal part-load ratio
  divides the request, net of the continuous resistive-defrost element's
  runtime-scaled zone heat, by the un-curtailed post-defrost capacity when
  the compressor is on control, and the OnDemand defrost draw follows
  EnergyPlus's `0.1528 * (rated / 1.01667) * time_fraction * rtf` with the
  input-power multiplier `0.954 * (1 - time_fraction)`. HPXML
  `<HeatingCapacityRetention>` now re-anchors the heating capacity curve
  to the OpenStudio-HPXML 47 F-preserving line (linear in outdoor
  temperature, exact at the 47 F rating, hitting the declared fraction at
  the declared temperature) instead of scaling every coefficient
  uniformly. No checkpoint version changes (`CHECKPOINT_VERSION` stays at
  `34`). See [docs/PHYSICS_DECISIONS.md](PHYSICS_DECISIONS.md).

  Four ASHP-bearing manifests re-capture against `7ba1ed0d9` (the
  remaining eight stay bitwise identical): `full_year_900s_dst` (the cz4a
  heat pump and heat pump water heater parity home, under the dst
  feature): `envelope_loads_kwh.hvac_heating_kwh` moves 10175.8234 to
  10185.5814 kWh, `total_energy_kwh.gross_consumption_kwh` 11313.0728 to
  11413.9896 kWh, `total_energy_kwh.per_end_use.hvac_heating` 5051.2399
  to 5157.2019 kWh, `efficiency.hvac_heating_cop` 2.0145 to 1.9750,
  `unmet_load_hours` 78.25 to 80.5 h, and `comfort_hours` 8681.75 to
  8679.5 h. `weather_wrap_900s` (the same cz4a home across the year
  boundary): `envelope_loads_kwh.hvac_heating_kwh` moves 289.2955 to
  288.2655 kWh, `duct_loss_kwh` 64.1029 to 63.8747 kWh,
  `gross_consumption_kwh` 235.9472 to 239.5919 kWh,
  `per_end_use.hvac_heating` 166.3516 to 170.3161 kWh,
  `per_end_use.water_heating` 13.1502 to 12.8305 kWh, and
  `efficiency.hvac_heating_cop` 1.7391 to 1.6925. `leap_year_february_900s`
  (the same cz4a home, February 2024 at 900 s): `hvac_heating_kwh` moves
  195.6972 to 195.7125 kWh, `gross_consumption_kwh` 164.9805 to 167.3920
  kWh, `per_end_use.hvac_heating` 93.3552 to 95.8157 kWh,
  `per_end_use.water_heating` 13.8910 to 13.8420 kWh, and
  `efficiency.hvac_heating_cop` 2.0963 to 2.0426. `fleet_mixed_offset`
  (three ResStock homes for one January week at 3600 s): home 1 moves
  `hvac_heating_kwh` 68.0820 to 68.0764 kWh, `gross_consumption_kwh`
  192.8272 to 193.2506 kWh, `per_end_use.hvac_heating` 34.6498 to
  35.0731 kWh, and `efficiency.hvac_heating_cop` 1.9649 to 1.9410; homes
  0 and 2 are bitwise unchanged. The eight untouched manifests are
  `consumer_shape_900s`, `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_same_offset_300s`,
  `full_year_hourly`, `month_boundary_billing_3600s`, and
  `resstock_2025_fleet`. All 13 Rust OCHRE parity fixtures pass; the 24 h
  OCHRE parity heating record moved 23.7491 to 24.4770 kWh and the 48 h
  thermal-trace heating record 22.7786 to 23.3257 kWh.

- 2026-12-17: thermostat setpoints follow OpenStudio-HPXML's strict-inversion
  midpoint reconciliation and the analytical minimum gap. The hardcoded
  `2 * hysteresis` minimum cooling-minus-heating separation is replaced by
  `min_setpoint_gap_c()` (`0` for a `deadband_offset` at or below `0.5`,
  `(2 * offset - 1) * hysteresis` above), and an HPXML hour whose cooling
  setpoint sits below its heating setpoint now moves both axes of that hour
  to the exact midpoint instead of widening the pair to a symmetric `2 C`
  band. The old rule silently lowered heating setpoints by up to `1.0 C` on
  valid homes and counted false `cross_tier_deadband_events` on them. See
  `docs/PHYSICS_DECISIONS.md`, "The thermostat's minimum setpoint gap is
  analytical, and strictly inverted HPXML pairs reconcile to the midpoint",
  and `docs/alignment/DIVERGENCES.md` D-052 for the OpenStudio-HPXML-versus-
  OCHRE divergence this leaves on inverted pairs.

  Three manifests are re-captured against `6640aec77`. `fleet_mixed_offset`:
  only home 0 (`bldg0000002`, whose seasonal cooling profile sits below its
  heating profile) moves, `envelope_loads_kwh.hvac_heating_kwh` `881.20` to
  `924.08 kWh` (`+42.88 kWh`), `unmet_load_hours` `0.0` to `45.0`,
  `comfort_hours` `168.0` to `123.0`,
  `total_energy_kwh.gross_consumption_kwh` and `net_energy_kwh` `137.91` to
  `138.32 kWh` (`+0.41 kWh`), per-end-use heating `8.40` to `8.80 kWh`,
  heating peak `0.0926` to `0.0952 kW`, and `peak_import_kw` `5.0077` to
  `5.0101 kW` (the envelope-load terms, infiltration, internal mass, opaque
  and window conduction, and the heating COP's final bits also move; homes
  1 and 2 are bitwise identical). `fleet_same_offset_300s`: the same
  building in three climates at `300 s` moves on every home, on home 0
  heating `34.10` to `49.02 kWh` (`+14.92 kWh`) and cooling `1.31` to
  `3.94 kWh` (`+2.64 kWh`), on home 1 heating `31.25` to `42.85 kWh`
  (`+11.59 kWh`) and cooling `16.63` to `21.94 kWh` (`+5.31 kWh`), and on
  home 2 heating `24.09` to `37.78 kWh` (`+13.69 kWh`) and cooling `4.36`
  to `8.76 kWh` (`+4.41 kWh`), with each home's per-end-use totals,
  COP and runtime fractions, envelope-load terms, rolling 15/30/60-minute
  peaks, `unmet_load_hours` and `comfort_hours` moving with them.
  `economizer_shoulder_season` changes only its health event count:
  `cross_tier_deadband_events` `1344` to `952`, removing `392` false
  cross-tier counts, with zero physics, energy, or other health changes.

  The other nine manifests (default and DST) stay bitwise identical
  (0-ULP). On the OCHRE parity corpus, the other twelve fixtures are
  bitwise unchanged and `resstock_bldg0112631_24h` (inverted `72 F / 68 F`)
  now initializes around the midpoint `21.111 C` (the pinned seeded draw is
  `20.860804493717858 C`) with its HVAC energy (`59.3228 kWh` against
  OCHRE `44.6493 kWh`, `+32.9 %`) and peak power (`1.0702 kW` against
  OCHRE `0.5147 kW`, `+107.9 %`) locked two-sided against OCHRE's fixed
  `1 C` gap (D-052). `CHECKPOINT_VERSION` (`34`) and every per-equipment
  HVAC checkpoint version are unchanged.

- 2026-12-17: ducted ideal-mode HVAC sizes from the pre-DSE demand. The
  ideal-capacity solve returns the served zone's post-DSE sensible demand
  `Q_zone_net`, while each unit's routing multiplies its delivered air by
  the duct distribution system efficiency (DSE), so every ducted
  ideal-mode consumer (the furnace duty fraction, the heat pump's
  staging, backup, and delivery predicates, and the cooling coil's
  capacity point, performance, and staging) fed the solver's post-DSE
  demand straight into pre-DSE capacity equations and delivered only
  `dse * Q_zone_net`: ducted homes drooped below their heating setpoint,
  sized variable-speed stages one bracket low, and starved emergency
  resistance backup when `C_hp * dse < Q_zone_net <= C_hp`. Each consumer
  now inverts the request through the canonical `pre_dse_capacity_w`
  (exact identity at `dse >= 1.0`, division capped to
  `signum * f64::MAX` on overflow, `0.0` fail-closed when `dse <= 0.0`,
  `dse` is non-finite, or `zone_load_w` is non-finite), and
  `ControlSignal::IdealCapacity` stays strictly post-DSE across the
  thermal solver, the feedback actor, and the sequential HVAC
  allocation. The `(1 - dse)` remainder lands in the duct zone. With
  available capacity, fan-free heating closes the solved sensible demand,
  and heat-pump backup residuals subtract blower heat; other fan-powered
  heating retains that heat. Cooling sizes total sensible plus latent
  capacity before economizer credit; after routing, the coil and
  economizer together close that total before fan heat, while the served
  sensible net follows the coil's `SHR` and fan heat. No checkpoint
  version changes (`CHECKPOINT_VERSION` stays at `34`). See
  [docs/PHYSICS_DECISIONS.md](PHYSICS_DECISIONS.md).

  Ten ducted golden manifests re-capture against `0e649e7cd` (including
  second-order coupled `total_energy_kwh.per_end_use.water_heating`
  movements on the eight manifests with electric water heating):
  `consumer_shape_900s` (a full 2018 year at 900 s, ResStock
  `bldg0176227`, gas furnace and central AC with ducts in a vented
  crawlspace): `envelope_loads_kwh.hvac_heating_kwh` moves 2226.7757 to
  2247.4414 kWh, `envelope_loads_kwh.hvac_cooling_kwh` 3336.1205 to
  3358.0484 kWh, `envelope_loads_kwh.duct_loss_kwh` -76.2256 to
  -75.5699 kWh, `total_energy_kwh.gross_consumption_kwh` 12189.7673 to
  12201.1207 kWh, `unmet_load_hours` 91.25 to 88.0 h, and
  `comfort_hours` 8668.75 to 8672.0 h (`per_end_use.water_heating` holds
  at 0.0 kWh, gas water heater).

  `full_year_hourly` (a full 2023 year at 3600 s, the cz2a gas furnace
  and AC parity home): `hvac_heating_kwh` moves 8010.3134 to 8340.4168
  kWh, `hvac_cooling_kwh` 587.6003 to 622.5279 kWh,
  `duct_loss_kwh` 1978.7454 to 2057.8170 kWh,
  `gross_consumption_kwh` 9215.4813 to 9244.2059 kWh,
  `per_end_use.water_heating` 3561.0040 to 3558.7507 kWh,
  `unmet_load_hours` 983.0 to 333.0 h, and `comfort_hours` 7777.0 to
  8427.0 h. `full_year_900s_dst` (the cz4a heat pump and heat pump water
  heater parity home, under the dst feature): `hvac_heating_kwh` moves
  10029.8136 to 10175.8234 kWh, `hvac_cooling_kwh` 409.3983 to 414.9481
  kWh, `duct_loss_kwh` 2146.0090 to 2177.3263 kWh,
  `gross_consumption_kwh` 11247.8805 to 11313.0728 kWh,
  `per_end_use.water_heating` 1058.3145 to 1055.1089 kWh,
  `unmet_load_hours` 166.75 to 78.25 h, and `comfort_hours` 8593.25 to
  8681.75 h. `leap_year_february_900s` (the same cz4a home, February
  2024 at 900 s): `hvac_heating_kwh` moves 192.8402 to 195.6972 kWh,
  `duct_loss_kwh` 42.7301 to 43.3632 kWh,
  `gross_consumption_kwh` 163.8398 to 164.9805 kWh,
  `per_end_use.water_heating` 13.9213 to 13.8910 kWh,
  `unmet_load_hours` 2.25 to 0.0 h, and `comfort_hours` 93.75 to 96.0 h.
  `weather_wrap_900s` (the same cz4a home across the year boundary):
  `hvac_heating_kwh` moves 283.3937 to 289.2955 kWh, `duct_loss_kwh`
  62.7952 to 64.1029 kWh, `gross_consumption_kwh` 232.3019 to
  235.9472 kWh, `per_end_use.water_heating` 12.5640 to 13.1502 kWh,
  `unmet_load_hours` 2.25 to 0.0 h, and `comfort_hours` 93.75 to 96.0 h.
  `month_boundary_billing_3600s` (the cz2a home across a billing month
  boundary): `hvac_heating_kwh` moves 653.9910 to 679.6496 kWh,
  `duct_loss_kwh` 172.6224 to 179.3950 kWh, `gross_consumption_kwh`
  356.5919 to 357.5668 kWh, `per_end_use.water_heating` 135.4287 to
  135.2367 kWh, `unmet_load_hours` 35.0 to 0.0 h, and `comfort_hours`
  253.0 to 288.0 h. `economizer_shoulder_season` (the cz2a home across
  two October weeks at 900 s): `hvac_heating_kwh` moves 220.7649 to
  226.5454 kWh, `hvac_cooling_kwh` 19.5897 to 21.7195 kWh,
  `duct_loss_kwh` 53.7509 to 54.7852 kWh, `gross_consumption_kwh`
  344.6931 to 345.2436 kWh, and `per_end_use.water_heating` 124.0012 to
  123.9751 kWh. `der_pv_battery_900s` (the pv-battery sample home whose
  ducted air conditioner serves the zone through an unvented attic, one
  June week at 900 s): `hvac_cooling_kwh` moves 2.4605 to 2.5791 kWh,
  `duct_loss_kwh` -0.6589 to -0.6907 kWh, `gross_consumption_kwh`
  159.2415 to 159.2863 kWh, and `per_end_use.water_heating` 41.4527 to
  41.4528 kWh. `der_pv_battery_ev_900s` (the cz6b pv-battery-ev parity
  home, one June week at 900 s): `hvac_heating_kwh` moves 7.8243 to
  8.0941 kWh, `hvac_cooling_kwh` 19.6403 to 20.1920 kWh, `duct_loss_kwh`
  -1.9327 to -1.9759 kWh, `gross_consumption_kwh` 231.1744 to 231.4902
  kWh, `per_end_use.water_heating` 54.2952 to 54.2963 kWh,
  `unmet_load_hours` 6.25 to 6.0 h, and `comfort_hours` 161.75 to 162.0 h.
  `fleet_mixed_offset` (three ResStock homes for one January week at
  3600 s): home 2 (the same `bldg0176227` ducted home) moves
  `hvac_heating_kwh` 82.4401 to 84.7411 kWh, `duct_loss_kwh` 15.8159 to
  16.2573 kWh, and `gross_consumption_kwh` 238.9206 to 239.0032 kWh
  (`per_end_use.water_heating` holds at 0.0 kWh); homes 0 and 1 are
  bitwise unchanged.

  The remaining two manifests stay bitwise identical:
  `fleet_same_offset_300s` (three copies of `bldg0000002`, whose home
  declares no duct systems, so the inversion is an exact identity) and
  `resstock_2025_fleet`. All 13 Rust OCHRE parity fixtures remain
  unchanged.

- 2026-12-16: inter-zone exterior-face longwave radiation and enclosed-zone
  ScriptF wiring. A non-same-zone inter-zone boundary's exterior face (a
  foundation ceiling, an attic floor, a garage ceiling, or a garage wall
  facing another enclosed zone) now radiates to the adjacent zone's star
  node with `G_rad = linearised_h_rad(e, T_REF_K) * A` instead of carrying
  the convection-only exterior film with zero longwave. The outer surface
  node and the star node are capacitance-free floating nodes reduced out by
  `reduce_floating_nodes()`, so the change adds no RC state variable; the
  exterior-face emissivity follows the resolved face (`0.90` opaque, `0.84`
  fenestration, and `0.05` for a radiant-barrier attic face). The
  enclosed-zone predicate now also includes `Garage`, which completes the
  experimental `ScriptF` wiring: in ScriptF the garage's material nodes are
  wired and its radiant and solar gain distributes area-weighted to its
  surfaces. Production StarMesh keeps its indoor-only material-node surface
  wiring, so an unconditioned enclosed zone's internal gain still lands on
  the zone air input there, exactly as for the attic and the foundation.

  Nine of the eleven default manifests re-capture against the v34 tree:
  `consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`; the DST
  `full_year_900s_dst` re-captures under `-F dst`. `fleet_same_offset_300s`
  (no enclosed unconditioned zone) and `resstock_2025_fleet` stay bitwise
  identical. Measured base-to-head envelope-load movements:
  `consumer_shape_900s` heating `1442.20` to `2226.78 kWh`, cooling
  `4451.14` to `3336.12 kWh`, and `opaque_conduction_kwh` `-3568.60` to
  `-4969.63 kWh`; `full_year_hourly` heating `7955.35` to `8010.31 kWh`,
  cooling `566.28` to `587.60 kWh`, and `opaque_conduction_kwh` `-3113.38`
  to `-3128.86 kWh`; `full_year_900s_dst` heating `9984.69` to
  `10029.81 kWh`, cooling `384.70` to `409.40 kWh`, and
  `opaque_conduction_kwh` `-3525.55` to `-3536.20 kWh`;
  `economizer_shoulder_season` heating `219.53` to `220.76 kWh` and
  `opaque_conduction_kwh` `-80.14` to `-80.57 kWh`;
  `month_boundary_billing_3600s` heating `648.93` to `653.99 kWh` and
  `opaque_conduction_kwh` `-235.12` to `-237.36 kWh`; `weather_wrap_900s`
  heating `282.72` to `283.39 kWh` and `opaque_conduction_kwh` `-101.15`
  to `-102.16 kWh`; `leap_year_february_900s` heating `191.97` to
  `192.84 kWh` and `opaque_conduction_kwh` `-71.66` to `-72.04 kWh`;
  `der_pv_battery_ev_900s` heating `7.94` to `7.82 kWh`, cooling `18.59`
  to `19.64 kWh`, and `opaque_conduction_kwh` `-23.82` to `-23.34 kWh`;
  `der_pv_battery_900s` cooling `2.39` to `2.46 kWh` and
  `opaque_conduction_kwh` `-41.66` to `-41.67 kWh`; and
  `fleet_mixed_offset` home 2 heating `46.28` to `82.44 kWh`
  (`opaque_conduction_kwh` `-15.66` to `-43.82 kWh`). The
  `cz4a_ashp_hpwh` pinned diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) re-captures
  with the coupling: the unconditioned zone-2 temperature moves from
  `-3.7437` to `-4.0957 C` and `opaque_solar_lwr_w` deepens (`-10143.5` to
  `-10145.5 W` on the first step). `CHECKPOINT_VERSION` moves from `33` to
  `34` (the production StarMesh change adds no state variable, while the
  experimental `ScriptF` `last_u` and nested LWR snapshot shapes move), so a
  v33 checkpoint is refused. The physics is recorded in `docs/PHYSICS_DECISIONS.md` and
  `docs/alignment/DIVERGENCES.md` D-051.

- 2026-12-16: PV roof attachment follows the envelope's own orientation.
  A PV array now attaches to the roof with the largest remaining area among
  the roofs tied on the smallest summed orientation difference (previously
  the first roof in boundary order), a flat roof or flat array (tilt at or
  below `1e-6` degrees) matches independently of azimuth, explicit
  attachments reserve their collector area before automatic placement, and
  automatic attachment runs largest capacity first. The HPXML
  `PVSystem/Location` element and the typed `mount_location` field resolve
  to a mount location that can detach an array from the roofs entirely
  (`ground` or `other`), and a non-roof mount carrying a roof attachment
  fails configuration closed. See `docs/PHYSICS_DECISIONS.md`, "PV roof
  attachment and coverage follow the envelope's own orientation".

  Only two manifests re-capture, both carrying the same building whose flat
  7 kW array moves from the small garage roof (41.5 % coverage) to the
  main roof it shades more lightly (10.8 % coverage):
  `consumer_shape_900s` and `fleet_mixed_offset`. The array's gross
  electrical generation is bitwise identical (0-ULP) in both; moving roof
  shading shifts that building's thermal trajectory and its derived HVAC,
  comfort, peak, energy, and energy-closure metrics. Representative
  (non-exhaustive) base-to-head movements:
  `consumer_shape_900s` heating `1430.25` to `1442.20 kWh` (`+11.95 kWh`),
  cooling `4506.39` to `4451.14 kWh` (`-55.25 kWh`),
  `envelope_loads_kwh.opaque_conduction_kwh` `-3567.05` to `-3568.60 kWh`
  (`-1.55 kWh`), `comfort_hours` `8683.25` to `8678.0`,
  `unmet_load_hours` `76.75` to `82.0`, cooling peak `2.53` to `2.43 kW`
  (`peak_import_kw` `4.703` to `4.701 kW`), `gross_consumption_kwh`
  `12553.67` to `12535.90 kWh`, `net_energy_kwh` `2060.80` to `2043.03 kWh`,
  and `renewable_energy_fraction` `0.8358` to `0.8370` (other envelope-load
  terms, HVAC COP and runtime fractions, rolling 15/30/60-minute peaks,
  per-end-use HVAC totals, and `health.energy_closure` also move);
  `fleet_mixed_offset` home 2 heating `45.95` to `46.28 kWh` (`+0.34 kWh`),
  `envelope_loads_kwh.opaque_conduction_kwh` `-15.77` to `-15.66 kWh`
  (`+0.11 kWh`), `gross_consumption_kwh` `237.61` to `237.62 kWh`,
  `net_energy_kwh` `173.83` to `173.84 kWh`, and `renewable_energy_fraction`
  `0.26844` to `0.26842` (other envelope-load terms, HVAC heating COP/peak,
  and per-end-use heating also move; the fixture's January week delivers no
  cooling, so its cooling metric stays `0.00 kWh`).

  The other ten manifests (default and DST) stay bitwise identical (0-ULP),
  and all 13 Rust OCHRE parity-corpus outputs are 0-ULP identical between
  the pre-fix baseline and this tree, proved by a paired bitwise comparison
  of the pre-fix baseline and candidate outputs (identical schemas, row
  counts and null masks, bitwise-identical values in every column).
  `CHECKPOINT_VERSION` (`33`) is unchanged.

- 2026-12-16: a declared HPXML load fraction no longer scales an HVAC
  unit's runtime delivery or meter. A `(zone, axis)` served by several
  systems, or by one partial system, is planned once at roster freeze:
  the systems are ordered by their HPXML source rank (OpenStudio-HPXML
  `get_hpxml_hvac_systems`, `hvac.rb:5482`), each is asked for its share
  of the remaining sensible load, an explicit zero or wrong-sign
  `IdealCapacity` request holds the member off instead of falling through
  to the committed thermostat duty (except under a heating-forcing
  `ModeOverride`, where it means no solved request arrived and the forced
  full-duty fallback runs; non-heating overrides do not create that exception),
  and a
  zero declared fraction holds
  `Standby` across `apply_control` and `refresh_ideal_capacity_staging`,
  and the unserved `1 - F` share is injected onto the dedicated
  `ResidualIdealHvac` category when the real systems deliver and at least
  one sits on an energized, non-islanded bus. At that change the residual
  was sensible-only: there was no ideal moisture-demand solve, so each
  real unit's latent delivery followed its own coil physics and the
  virtual remainder carried no latent (the 2026-12-19 entry above adds the
  current 10 C residual condensation). A single full-fraction system keeps the
  untouched legacy path bit for bit. On that legacy single-zone path,
  fraction-aware autosizing scales the raw zone design heating, cooling,
  and backup loads by the axis fraction before ACCA Manual S oversizing
  and `<AutosizingLimits>` clamps, so a partial system is sized once to
  `f * Q_design` and delivers up to its whole nameplate with no `f^2`
  starvation; a resolved
  fraction of `0.0` skips sizing and keeps the positive-capacity floor
  while runtime stays in `Standby`.

  One golden manifest re-captures against `fda3e7b7c`:
  `fleet_same_offset_300s` (three `bldg0000002` homes, the Room AC at
  `f = 0.4` on active cooling at 300 s). On home 0,
  `envelope_loads_kwh.hvac_cooling_kwh` moves 2.7854 to 1.3055 kWh,
  `total_energy_kwh.per_end_use.hvac_cooling` 1.3874 to 0.7434 kWh,
  `envelope_loads_kwh.hvac_heating_kwh` 33.7213 to 34.1045 kWh,
  `total_energy_kwh.gross_consumption_kwh` 35.8213 to 35.1810 kWh,
  `efficiency.hvac_cooling_cop` 2.0077 to 1.7560, `unmet_load_hours`
  2.4167 to 0.5833 h, and `comfort_hours` 45.5833 to 47.4167 h. On home
  1, `hvac_cooling_kwh` moves 18.1193 to 16.6309 kWh,
  `per_end_use.hvac_cooling` 8.6091 to 10.0873 kWh, `hvac_heating_kwh`
  28.5668 to 31.2529 kWh, `gross_consumption_kwh` 42.9939 to 44.4977 kWh,
  `hvac_cooling_cop` 2.1047 to 1.6487, `unmet_load_hours` 23.1667 to
  0.9167 h, and `comfort_hours` 24.8333 to 47.0833 h. On home 2,
  `hvac_cooling_kwh` moves 8.7088 to 4.3572 kWh,
  `per_end_use.hvac_cooling` 4.4190 to 2.6380 kWh, `hvac_heating_kwh`
  23.5425 to 24.0945 kWh, `gross_consumption_kwh` 38.7559 to 36.9802 kWh,
  `hvac_cooling_cop` 1.9708 to 1.6517, `unmet_load_hours` 11.5833 to
  1.0833 h, and `comfort_hours` 36.4167 to 46.9167 h. The other eleven
  golden manifests (ten default and `full_year_900s_dst`) run at
  `f = 1.0` on a single full-fraction system or carry no active
  partial-fraction group and stay bitwise identical, as do all 13 Rust
  OCHRE parity fixtures.

- 2026-12-16: ground-coupled envelope physics. A below-grade
  `<FoundationWall>` resolves through a typed SI construction and the ISO
  13370:2017 steady-state and whole-basement periodic wall model (with the
  ground-coupled wall split into a below-grade boundary plus an outdoor
  above-grade strip and the attached apertures reattached, and each member
  wall of a mixed-basement group sized at its own steady-state burial depth),
  a slab's whole-slab insulation sits below the concrete capacitor, the
  StarMesh slab surface takes the exact Schur/Norton solar and radiant
  injection, a floor warmer than the zone air gains the conservative TARP
  upward buoyancy, and the floor heat-gain diagnostic includes the projected
  floor-to-air transfer so `envelope_loads_kwh.opaque_conduction_kwh` and
  `Floor Heat Gain - Indoor (W)` carry the same convection. The change
  removes the legacy `Soil-12in` / `*FicR` over-coupling, so the
  ground-coupled winter heating draw falls and the summer cooling draw rises
  toward the physical value.

  Nine of the eleven default manifests re-capture against `6e225b246`:
  `consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`; the DST
  `full_year_900s_dst` re-captures under `-F dst`. Measured base-to-head
  envelope-load movements (`6e225b246` to head): `full_year_hourly` heating
  `8001.56` to `7955.35 kWh`, cooling `549.62` to `566.28 kWh`, and
  `opaque_conduction_kwh` `-4222.79` to `-3113.38 kWh`;
  `consumer_shape_900s` heating `1469.38` to `1430.25 kWh`, cooling
  `4469.31` to `4506.39 kWh`, and `opaque_conduction_kwh` `-3475.15` to
  `-3567.05 kWh`; `full_year_900s_dst` heating `10034.29` to `9984.69 kWh`,
  cooling `363.45` to `384.70 kWh`, and `opaque_conduction_kwh` `-4575.64`
  to `-3525.55 kWh`; `economizer_shoulder_season` heating `222.31` to
  `219.53 kWh`, cooling `19.63` to `19.55 kWh`, and `opaque_conduction_kwh`
  `-98.78` to `-80.14 kWh`; `month_boundary_billing_3600s` heating `652.02`
  to `648.93 kWh` and `opaque_conduction_kwh` `-274.36` to `-235.12 kWh`;
  `weather_wrap_900s` heating `283.60` to `282.72 kWh` and
  `opaque_conduction_kwh` `-108.83` to `-101.15 kWh`;
  `leap_year_february_900s` heating `192.60` to `191.97 kWh` and
  `opaque_conduction_kwh` `-88.31` to `-71.66 kWh`; `der_pv_battery_900s`
  now delivers `2.39 kWh` of cooling where the base delivered `0.00 kWh`
  (moving cooling COP and seasonal EER from null to `2.5315` and `8.6380`,
  and `opaque_conduction_kwh` from `-66.83` to `-41.66 kWh`);
  `der_pv_battery_ev_900s` heating `8.01` to `7.94 kWh`, cooling `17.81` to
  `18.59 kWh`, and `opaque_conduction_kwh` `-56.42` to `-23.82 kWh`; and
  `fleet_mixed_offset` home 1 heating `69.64` to `68.08 kWh`
  (`opaque_conduction_kwh` `-60.49` to `-54.99 kWh`) and home 2 heating
  `50.19` to `45.95 kWh` (`opaque_conduction_kwh` `-11.66` to `-15.77 kWh`).
  `fleet_same_offset_300s` (a building with neither a slab nor a
  ground-coupled wall) and `resstock_2025_fleet` (three crawlspace homes
  with no conditioned slab) stay bitwise identical. The `cz4a_ashp_hpwh`
  pinned diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  against the combined SI `var` units and ground-model physics.

  `CHECKPOINT_VERSION` moves from `32` to `33` and the thermal snapshot
  schema from `3` to `4`: the snapshot now carries the pre-buoyancy input
  vector `floor_buoyancy_pre_u`, so a v32 checkpoint is refused and a v33
  continuous-versus-resumed run stays bitwise identical. The physics is
  recorded in `docs/PHYSICS_DECISIONS.md` and `docs/alignment/DIVERGENCES.md`
  D-048 and D-049.

- 2026-12-16: ResStock CSV weather now evaluates at the barometric pressure of
  each dwelling's resolved site elevation instead of the parse-time sea-level
  placeholder. The simplified 8-column CSV carries no pressure column, so the
  loader synthesized `101.325 kPa` at `0.0 m` and every runtime consumer read
  that shared vector; a home at `988.0092 m` therefore simulated about `12.6%`
  high in barometric pressure. A weather series now records whether its
  pressure is explicit or elevation-derived, `StepWeatherEvaluator`
  precomputes one ISA scalar from the resolved site elevation and routes the
  step, forcing-table, and initialization read sites through it, and
  elevations outside the finite `[-500.0, 9000.0] m` range fail closed at the
  input and evaluator boundaries. EPW, TMY3, PSM3, and synthetic weather keep
  their explicit per-row pressure bitwise. See `docs/PHYSICS_DECISIONS.md`,
  "Site-resolved barometric pressure follows the resolved elevation, not the
  parse-time placeholder".

  Four manifests re-capture against `7cb41601a`: `consumer_shape_900s`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, and `resstock_2025_fleet`.
  The other eight stay bitwise identical: `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `full_year_900s_dst`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`; all eight read EPW
  weather, which carries its own pressure column. The 13 complete OCHRE parity
  fixtures (also EPW-only) are bitwise identical between the parent commit and
  the re-baselined tree, and `CHECKPOINT_VERSION` (`32`) is unchanged.

  `consumer_shape_900s` (`bldg0176227`, `26.2 ft = 7.98576 m`,
  `101.229103 kPa`, `-0.095%`) moves 13 frame columns: `Total Electric Power
  (kW)`, `Total Gas Power (therms/hour)`, `Total Reactive Power (kVAR)`,
  `Temperature - Indoor (C)`, `Gas Furnace Electric Power (kW)`, `Gas Furnace
  Gas Power (therms/hour)`, `Air Conditioner Electric Power (kW)`, `Gas Water
  Heater Gas Power (therms/hour)`, `HVAC Heating End Use Electric Power (kW)`,
  `HVAC Cooling End Use Electric Power (kW)`, `Temperature - Zone_2 (C)`,
  `Temperature - Zone_3 (C)`, and `Unmet HVAC Load (C)`. Its metrics: heating
  falls from `1470.77` to `1469.38` kWh while cooling rises from `4469.10` to
  `4469.31` kWh; the cooling COP falls `2.523250` to `2.522850` and the
  heating runtime fraction `0.123516` to `0.123430`; unmet load hours rise
  `75.75` to `76.25` and comfort hours fall `8684.25` to `8683.75`; gross
  consumption rises `12543.29` to `12543.61` kWh and net energy `2050.43` to
  `2050.75` kWh; the cooling peak rises `2.4318` to `2.4333` kW and peak
  import `4.700909` to `4.701032` kW; duct losses deepen `-392.23` to `-392.53`
  kWh.

  `fleet_mixed_offset` (three homes) moves 12 aggregate columns (`Total
  Electric Power (kW)`, `Total Gas Power (therms/hour)`, `Total Reactive Power
  (kVAR)`, `Temperature - Indoor (C)`, `Gas Boiler Electric Power (kW)`, `Gas
  Boiler Gas Power (therms/hour)`, `Gas Water Heater Gas Power
  (therms/hour)`, `HVAC Heating End Use Electric Power (kW)`, `Water Heating
  End Use Electric Power (kW)`, `Unmet HVAC Load (C)`, `ASHP Heater Electric
  Power (kW)`, `Electric Resistance Water Heater Electric Power (kW)`) and the
  homes' `total_energy_kwh` and `peak_power_kw`. The homes resolve to
  `100.941122 kPa` (`32.004 m`), `90.005363 kPa` (`988.0092 m`), and
  `101.229103 kPa` (`7.98576 m`). Heating falls in every home (`882.27` to
  `881.20`, `70.75` to `69.64`, and `50.24` to `50.19` kWh); the `988.0092 m`
  home's infiltration moves most (`-22.06` to `-19.61` kWh) with its
  ventilation (`-3.82` to `-3.55` kWh), and its water heating falls by
  `1.61e-5` kWh (`27.220211` to `27.220195` kWh).

  `fleet_same_offset_300s` (three homes, each with a room AC, all resolving to
  `100.941122 kPa` at `32.004 m`) moves 11 aggregate columns (`Total Electric
  Power (kW)`, `Total Gas Power (therms/hour)`, `Total Reactive Power (kVAR)`,
  `Temperature - Indoor (C)`, `Gas Boiler Electric Power (kW)`, `Gas Boiler
  Gas Power (therms/hour)`, `Room AC Electric Power (kW)`, `Gas Water Heater
  Gas Power (therms/hour)`, `HVAC Heating End Use Electric Power (kW)`, `HVAC
  Cooling End Use Electric Power (kW)`, `Unmet HVAC Load (C)`) and the homes'
  `total_energy_kwh` and `peak_power_kw`. Heating falls in every home
  (`33.77` to `33.72`, `28.61` to `28.57`, and `23.58` to `23.54` kWh) while
  the homes' cooling COP falls (`2.011126` to `2.007707`, `2.108023` to
  `2.104674`, and `1.974162` to `1.970784`).

  `resstock_2025_fleet` (the assembled 2025 fleet, three homes at
  `101.217029 kPa`, `29.5 ft = 8.9916 m`) moves 8 aggregate columns (`Total
  Electric Power (kW)`, `Total Reactive Power (kVAR)`, `Temperature - Indoor
  (C)`, `Room AC Electric Power (kW)`, `Heat Pump Water Heater Electric Power
  (kW)`, `HVAC Cooling End Use Electric Power (kW)`, `Water Heating End Use
  Electric Power (kW)`, and `Unmet HVAC Load (C)`); the largest cell moves are
  the heat pump water heater (`7.067` kW) and total electric power (`7.089`
  kW). Its `covered_weight`, `homes`, and `fleet_report` products stay bitwise
  identical.

- 2026-12-16: `HeatPumpWH` now sub-steps any timestep longer than `300 s`
  internally. At `dt > 300 s` the step partitions `dt` into exact
  integer-nanosecond substeps of at most `300 s` (`900 s` becomes `3 x 300 s`,
  `3600 s` becomes `12 x 300 s`), re-evaluates thermostat control, the
  compressor/backup dispatch, the COP and capacity curves, and the tank every
  substep, and publishes energy-weighted outer-step averages (electric,
  reactive, delivered heat, zone/wall/latent gains, unmet load, and jacket
  loss all accumulate `power * dt_sub` and divide once by the outer `dt`). The
  `dt <= 300 s` path is a single substep through the shared substep
  evaluation and `commit_step` path, and its result is bitwise identical to
  the pre-change single-step result, so every `dt <= 300 s` run stays bitwise
  identical: the 60 s `resstock_2025_fleet`
  and 300 s `fleet_same_offset_300s` golden manifests and all 13 60 s OCHRE
  parity fixtures are unchanged. Three 900 s `cz4a_ashp_hpwh` manifests move
  because their 900 s HPWH steps now sub-step: `weather_wrap_900s`,
  `leap_year_february_900s`, and `full_year_900s_dst` (`-F dst`). The other
  nine golden manifests (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly`,
  `month_boundary_billing_3600s`, and `resstock_2025_fleet`) stay bitwise
  identical. See `docs/PHYSICS_DECISIONS.md`, "Coarse-step HeatPumpWH
  sub-steps at 300 s with exact outer-step aggregation".

  `weather_wrap_900s` (4-day window from 2023-12-30) moves 9 frame columns:
  `Total Electric Power (kW)`, `Total Reactive Power (kVAR)`, `Temperature -
  Indoor (C)`, `ASHP Heater Electric Power (kW)`, `Heat Pump Water Heater
  Electric Power (kW)`, `HVAC Heating End Use Electric Power (kW)`, `Water
  Heating End Use Electric Power (kW)`, `Temperature - Attic (C)`, and `Unmet
  HVAC Load (C)`. Its electric end uses (`total_energy_kwh.per_end_use`) move
  as follows: `water_heating` rises `12.181` to `12.937` kWh and
  `hvac_heating` falls `163.959` to `163.123` kWh. Its envelope thermal
  heating load (`envelope_loads_kwh.hvac_heating_kwh`) falls `284.994` to
  `283.602` kWh; `comfort_hours` rises `92.75` to `93.25` and
  `unmet_load_hours` falls `3.25` to `2.75`; the heating COP and runtime
  fraction move `1.738206` to `1.738581` and `0.963542` to `0.96875`; net
  energy falls `232.585` to `232.506` kWh and peak import falls `6.8711` to
  `6.5094` kW. The envelope ledgers (`envelope_loads_kwh`) move with the
  coupled zone: `opaque_conduction` `-110.743` to `-108.829`,
  `window_conduction` `-80.079` to `-80.052`, `ventilation` `-71.587` to
  `-71.563`, `infiltration` `-10.484` to `-10.481`, `internal_mass` `6.770`
  to `7.002`, and `duct_loss` `63.150` to `62.841` kWh. Its warm-up changes
  from converged in 2 days to the 25-day cap without convergence: the final
  maximum-temperature residual is `0.415623` delta C against the `0.4`
  tolerance (minimum-temperature residual `0.006230` delta C), so health
  records the non-convergence and the run proceeds with the documented
  warning.

  `leap_year_february_900s` (5-day window from 2024-02-27) moves the same 9
  frame columns. Its electric end uses (`total_energy_kwh.per_end_use`) move
  as follows: `water_heating` rises `13.744` to `13.923` kWh and
  `hvac_heating` falls `92.027` to `92.020` kWh. Its envelope thermal heating
  load (`envelope_loads_kwh.hvac_heating_kwh`) rises `192.384` to `192.597`
  kWh; `comfort_hours` rises `93.5` to `93.75` and `unmet_load_hours` falls
  `2.5` to `2.25`; the heating COP rises `2.090519` to `2.093001` while its
  runtime fraction falls `0.9375` to `0.929688`; net energy rises `163.505`
  to `163.676` kWh. Its envelope ledgers (`envelope_loads_kwh`) move slightly
  with the coupled zone (`opaque_conduction` `-88.542` to `-88.310`,
  `window_conduction` `-51.231` to `-51.242`, `ventilation` `-44.019` to
  `-44.028`, `infiltration` `-4.130` to `-4.128`, `internal_mass` `5.995` to
  `5.914`, and `duct_loss` `42.629` to `42.676` kWh).

  `full_year_900s_dst` (full year 2023, `-F dst`) moves 11 frame columns:
  `Total Electric Power (kW)`, `Total Reactive Power (kVAR)`, `Temperature -
  Indoor (C)`, `ASHP Heater Electric Power (kW)`, `ASHP Cooler Electric Power
  (kW)`, `Heat Pump Water Heater Electric Power (kW)`, `HVAC Heating End Use
  Electric Power (kW)`, `HVAC Cooling End Use Electric Power (kW)`, `Water
  Heating End Use Electric Power (kW)`, `Temperature - Attic (C)`, and `Unmet
  HVAC Load (C)`. Its electric end uses (`total_energy_kwh.per_end_use`) move
  as follows: `water_heating` rises `1038.991` to `1057.977` kWh (with peak
  water heating draw rising `0.6607` to `4.501` kW), `hvac_heating` falls
  `4989.148` to `4983.868` kWh, and `hvac_cooling` falls `381.774` to
  `377.090` kWh. Its envelope thermal loads (`envelope_loads_kwh`) move from
  `10047.125` to `10034.294` kWh for `hvac_heating_kwh` and from `372.560` to
  `363.454` kWh for `hvac_cooling_kwh`; `comfort_hours` rises `8569.0` to
  `8592.0` and `unmet_load_hours` falls `191.0` to `168.0`; the cooling COP
  falls `0.975864` to `0.963840` and the cooling seasonal EER falls
  `3.329785` to `3.288758`, while the heating COP is essentially flat
  (`2.013796` to `2.013355`); net energy rises `11219.812` to `11228.832`
  kWh. The envelope ledgers (`envelope_loads_kwh`) move with the coupled
  zone: `opaque_conduction` `-4569.211` to `-4575.643`, `window_conduction`
  `-3068.960` to `-3070.792`, `ventilation` `-2757.979` to `-2758.678`,
  `infiltration` `-296.406` to `-296.663`, `internal_mass` `447.840` to
  `447.033`, and `duct_loss` `2156.722` to `2155.579` kWh.

- 2026-12-15: a ResStock AMY CSV's opaque sky cover is now estimated from the
  measured diffuse fraction, `N = 10.0 * (DHI / GHI)²` tenths on daytime rows
  (`GHI >= 25.0 W/m²`), with linear interpolation across dark runs of at most
  48 hours, the nearest anchor held at the year's edges, and EnergyPlus's
  missing-data default of `5.0` tenths on longer dark runs; optional
  authoritative `Horizontal Infrared Radiation Intensity` and `Opaque Sky
  Cover` columns take precedence when present. The loader previously
  hardcoded clear sky (`N = 0.0`) all year. See `docs/PHYSICS_DECISIONS.md`,
  "A ResStock CSV's opaque sky cover is the measured diffuse fraction
  squared, not clear sky". Against measured horizontal infrared across the
  47 unique EPW files (928,584 valid rows) the estimated sky temperature's
  mean absolute error falls from `3.82` to `2.22 K` and its mean bias from
  `-3.79` to `-0.08 K`; across the 45 hourly files the mean absolute error
  falls from `3.86` to `2.08 K` and the mean bias from `-3.82` to `+0.29 K`
  (the two cohorts are reported separately, never pooled). The warmer,
  cloudier sky cuts heating loads wherever heating operates and raises
  cooling loads wherever cooling operates, relative to the clear-sky
  assumption.

  Four manifests re-capture against `6acb7308c`:
  `consumer_shape_900s`, `fleet_mixed_offset`, `fleet_same_offset_300s`, and
  `resstock_2025_fleet`. The other eight stay bitwise identical:
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`, and
  `weather_wrap_900s`; all eight read EPW weather, which carries its own sky
  cover and infrared fields, and the OCHRE parity corpus (also EPW-only)
  together with `CHECKPOINT_VERSION` (`32`) is unchanged with them.

  `consumer_shape_900s` (gas furnace, air conditioner, gas water heater) has
  13 frame columns moving: `Total Electric Power (kW)`, `Total Gas Power
  (therms/hour)`, `Total Reactive Power (kVAR)`, `Temperature - Indoor (C)`,
  `Gas Furnace Electric Power (kW)`, `Gas Furnace Gas Power (therms/hour)`,
  `Air Conditioner Electric Power (kW)`, `Gas Water Heater Gas Power
  (therms/hour)`, `HVAC Heating End Use Electric Power (kW)`, `HVAC Cooling
  End Use Electric Power (kW)`, `Temperature - Zone_2 (C)`, `Temperature -
  Zone_3 (C)`, and `Unmet HVAC Load (C)`. Its metrics: heating falls from
  `1611.42` to `1470.77` kWh while cooling rises from `4336.91` to `4469.10`
  kWh; the cooling COP improves `2.5111` to `2.5232` and the cooling runtime
  fraction `0.3053` to `0.3140`; heating runtime falls `0.1323` to `0.1235`
  with its COP unchanged at rounding precision; unmet load hours fall
  `77.75` to `75.75` and comfort hours rise `8682.25` to `8684.25`; net
  energy rises `2011.44` to `2050.43` kWh and gross consumption `12504.30`
  to `12543.29` kWh; the cooling peak shifts `2.4711` to `2.4318` kW and
  peak import rises `4.6929` to `4.7009` kW; duct losses deepen `-345.30`
  to `-392.23` kWh.

  `fleet_mixed_offset` (three homes, gas boilers and water heating, one
  ASHP) moves 12 aggregate columns (`Total Electric Power (kW)`, `Total Gas
  Power (therms/hour)`, `Total Reactive Power (kVAR)`, `Temperature - Indoor
  (C)`, `Gas Boiler Electric Power (kW)`, `Gas Boiler Gas Power
  (therms/hour)`, `Gas Water Heater Gas Power (therms/hour)`, `HVAC Heating
  End Use Electric Power (kW)`, `Water Heating End Use Electric Power (kW)`,
  `Unmet HVAC Load (C)`, `ASHP Heater Electric Power (kW)`, `Electric
  Resistance Water Heater Electric Power (kW)`) and the homes'
  `total_energy_kwh` and `peak_power_kw`. Heating falls in every home
  (`887.14` to `882.27`, `71.94` to `70.75`, and `59.19` to `50.24` kWh) and
  net energy follows (`137.97` to `137.92`, `194.65` to `194.11`, and
  `174.30` to `173.98` kWh); water heating moves at most `4.3e-7` in
  relative terms (`27.220223` to `27.220211` kWh on home 1) and cooling
  stays bitwise identical in all three homes.

  `fleet_same_offset_300s` (three homes, each with a room AC) moves 11
  aggregate columns (`Total Electric Power (kW)`, `Total Gas Power
  (therms/hour)`, `Total Reactive Power (kVAR)`, `Temperature - Indoor (C)`,
  `Gas Boiler Electric Power (kW)`, `Gas Boiler Gas Power (therms/hour)`,
  `Room AC Electric Power (kW)`, `Gas Water Heater Gas Power (therms/hour)`,
  `HVAC Heating End Use Electric Power (kW)`, `HVAC Cooling End Use Electric
  Power (kW)`, `Unmet HVAC Load (C)`) and the homes' `total_energy_kwh` and
  `peak_power_kw`. Cooling rises in every home (`2.56` to `2.78`, `17.77` to
  `18.13`, and `8.04` to `8.71` kWh) and heating falls (`35.85` to `33.77`,
  `29.97` to `28.61`, and `25.35` to `23.58` kWh); unmet load hours rise
  across all three homes (`2.33` to `2.42`, `22.83` to `23.17`, and `10.33`
  to `11.58` h) as the warmer nights lift cooling duty, and the cooling
  peaks rise (`0.3631` to `0.3641`, `0.4141` to `0.4143`, and `0.3644` to
  `0.3674` kW).

  `resstock_2025_fleet` (the assembled 2025 fleet) moves 8 aggregate
  columns (`Total Electric Power (kW)`, `Total Reactive Power
  (kVAR)`, `Temperature - Indoor (C)`, `Room AC Electric Power (kW)`, `Heat
  Pump Water Heater Electric Power (kW)`, `HVAC Cooling End Use Electric
  Power (kW)`, `Water Heating End Use Electric Power (kW)`, and `Unmet HVAC
  Load (C)`); the aggregate's `Total Gas Power (therms/hour)` column and the
  `covered_weight`, `homes`, and `fleet_report` products stay bitwise
  identical.

- 2026-12-15: the airflow sensible diagnostics now close at the committed
  post-step zone temperature `T_z^{n+1}` instead of the pre-step `T_z^n`,
  and the zone air heat-balance residual reads the discrete coupling
  operator that actually stepped. Each `InfiltrationCoupling` carries three
  additive component conductances (infiltration, forced ventilation after
  balanced recovery, natural ventilation) that partition `h_inf_w_k`; the
  integrate pass re-derives the reported `infiltration_w`, `ventilation_w`,
  `natural_ventilation_w`, `combined_airflow_sensible_w` and per-zone
  `infiltration_by_zone` at the committed temperature without re-solving
  the AFN, AIM-2, duct-leakage, or humidity passes. `zone_air_balance_residual_w`
  now sums the operator's own coupling entries at the zone node and reads
  the active forced-flow variant's precomputed exchange row, removing the
  pre-step-temperature error and the double-counted folded forced
  conductance. This is a reporting-only change: every manifest's zone
  temperatures, HVAC energy, electric/gas energy, and billing are bitwise
  identical under this change alone. On the five non-interlock manifests
  only `infiltration_kwh` and `ventilation_kwh` move: `der_pv_battery_900s`
  (infiltration -1.032 to -1.027 kWh, ventilation -14.149 to -13.360 kWh),
  `fleet_mixed_offset` (home 0 infiltration -459.399 to -459.385 kWh; home 1
  infiltration -22.046 to -22.028 kWh, ventilation -3.632 to -3.621 kWh;
  home 2 infiltration -60.868 to -60.743 kWh), `leap_year_february_900s`
  (infiltration -4.132 to -4.130 kWh, ventilation -44.030 to -44.019 kWh),
  `month_boundary_billing_3600s` (infiltration -27.369 to -27.366 kWh,
  ventilation -201.952 to -201.949 kWh), and `weather_wrap_900s`
  (infiltration -10.486 to -10.484 kWh, ventilation -71.581 to -71.587 kWh).
  Together with the interlock entry below, all eleven metrics-bearing
  manifests re-capture (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_900s_dst`,
  `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`),
  `resstock_2025_fleet` carries `metrics = []`, and the
  `diagnostics_cz4a.csv` pin is unchanged (its columns carry no airflow
  gain).

- 2026-12-15: operable windows now close while an indoor space-conditioning
  unit is calling or will deliver (the default `close_on_hvac = true`
  interlock). The step pipeline previews each indoor HVAC unit's call in Step
  1c, closes the windows for the ideal-capacity solve when one calls or
  delivers, re-solves once when the open-window solve produced flow and an
  ideal unit will deliver, and reconciles actor control changes in Step 2c.
  The integrate pass also closes the windows when a fan actually
  delivered. Seven manifests carry the per-dwelling HVAC/operable-window
  overlap and are re-captured: `consumer_shape_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_same_offset_300s`, `full_year_900s_dst`, `full_year_hourly`, and
  `resstock_2025_fleet`. On `consumer_shape_900s` closing windows during
  cooling raises `envelope_loads_kwh.hvac_cooling_kwh` 3497.48 to 4336.91 kWh
  and gross consumption 12234.21 to 12504.30 kWh while cutting
  `unmet_load_hours` 135.5 to 77.75 h and raising `comfort_hours` 8624.5 to
  8682.25 h; on `full_year_hourly` `hvac_cooling_kwh` moves 492.93 to
  549.62 kWh and gross consumption 9180.28 to 9199.74 kWh; on
  `full_year_900s_dst` `hvac_cooling_kwh` moves 352.44 to 372.56 kWh and
  gross consumption 11215.03 to 11219.81 kWh. The other five manifests stay
  bitwise identical under the interlock alone: `der_pv_battery_900s`,
  `fleet_mixed_offset`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`. The actual-port
  dehumidifier failsafe is scoped to standalone dehumidifiers, so heat-pump
  water heaters sharing the dehumidification thermal category do not close
  the windows; `full_year_900s_dst` includes that correction.

- 2026-12-15: `peak_power_kw.per_end_use` now reports kilowatts. The
  metrics calculator held each end use's peak instantaneous power in an
  SI-watt accumulator (the unit its checkpoint section stores) but
  `finish()` copied that raw watt value into the kW-named field
  unconverted, a 1000x mismatch against the field's contract, its
  sibling kW fields (`peak_power_kw.rolling` and
  `grid_interaction_metrics`), and the frame's
  `* End Use Electric Power (kW)` source columns. The peak now converts
  once to kW at the reporting boundary. The accumulator and the
  checkpoint section stay in watts (`CHECKPOINT_VERSION` stays `32`, and
  a restored checkpoint finalizes in kW), a `NEG_INFINITY` sentinel from
  an end use with no finite reading still finalizes as `0.0`, and finite
  peaks pass through unclamped, so an all-negative PV generation series
  keeps its signed peak and signed zero stays signed. Every other metric
  field, the frame and fleet and billing Parquet products, `resolved`,
  and `health` are bitwise unchanged.

  Eleven metrics-bearing manifests re-capture: `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `weather_wrap_900s`, and `full_year_900s_dst`. In each, only the
  nonzero `peak_power_kw.per_end_use` entries move, each scaling by
  exactly 1/1000 (112 nonzero entries across the corpus; the 12 zero
  entries stay put), and only the capture provenance moves with them.
  `resstock_2025_fleet` (whose `metrics` list is empty) stays
  byte-for-byte unchanged.

- 2026-12-15: reactive power is split into its base SI unit and the OCHRE
  reporting spelling. `Unit::VoltAmpereReactive` is now the base SI `var`
  with identity `from_si`/`to_si`, and the new
  `Unit::KilovoltAmpereReactive` is `kVAR` with `/ 1000` and `* 1000`. The
  diagnostics column `electrical_net_var` therefore emits SI `var`
  instead of `kVAR`, removing its former 1000x under-reporting; for
  example, the `cz4a_ashp_hpwh` midnight hour's
  step 7 moves from `3.8418` to `3841.8347`. Every OCHRE/calibration
  `kVAR` reporting column (the total and the per-equipment reactive power
  columns) keeps its `kVAR` unit and numeric values. The equipment
  telemetry key `reactive_power_kvar` keeps its legacy name and SI `var`
  numeric values, and the calibration
  `hares:units["reactive_power_var"]` Arrow metadata now reads `var`
  instead of `kVAR`. No golden manifest moves: all twelve `frame_golden`
  manifests stay strictly 0-ULP bitwise identical in the default and DST
  profiles. The `cz4a_ashp_hpwh` fixture's pinned per-step diagnostics
  snapshot (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is
  recaptured from the live run with only the `electrical_net_var` column
  changed across all 60 rows.

- 2026-12-14: the heat pump water heater's COP and capacity performance
  curves evaluate over an inlet wet-bulb domain of `(0.0, 100.0)` C,
  replacing the legacy `(5.0, 45.0)` C bounds. This matches the
  `[0, 100] x [0, 100]` C curve domains OpenStudio-HPXML's
  `waterheater.rb` and EnergyPlus's
  `WaterHeaterHeatPumpWrappedCondenser.idf` use. HARES keeps the `0.0 C`
  lower bound from OpenStudio-HPXML and EnergyPlus (diverging from OCHRE,
  which evaluates its curves unclamped below zero), so a wet bulb under
  `0.0 C` clamps to the `0.0 C` polynomial. Separately, inoperable COP or
  capacity curve outputs (COP below the First-Law `1.0` floor,
  nonpositive capacity, or non-finite values) now lock the compressor out
  at the control layer and contribute zero compressor power and zero heat
  delivery instead of dividing by a near-zero or `1e-6`-clamped COP; that
  lockout is bitwise neutral on every golden fixture, and the widened
  domain is the only source of movement in this entry.

  Exactly one manifest re-captures against `f4aa3b80d`:
  `full_year_900s_dst`. Its living-space heat pump water heater is the
  only one whose inlet wet-bulb trajectory leaves the legacy
  `(5.0, 45.0)` C domain inside its window. The widened bounds change the
  compressor's curve output from that first out-of-domain step on, and the
  compressor's changed zone heat exchange carries the indoor temperature
  and the air-to-air heat pump columns with it as coupling; the frame's
  first differing digest block bounds that step to rows 288 to 383, all on
  January 4 (with the two cooling columns first diverging in block 155,
  rows 14880 to 14975). Its metrics move:

  - `efficiency.hvac_heating_cop` 2.01412163 to 2.01393577 and
    `efficiency.hvac_heating_runtime_fraction` 0.58558790 to 0.58598744;
    `efficiency.hvac_cooling_cop` (0.941721853134647 to
    0.9417218531346488) and `efficiency.hvac_cooling_seasonal_eer`
    (3.2132883417866407 to 3.213288341786647) shift only at floating-point
    rounding precision, while `comfort_hours`, `unmet_load_hours`, and
    `efficiency.hvac_cooling_runtime_fraction` stay bitwise identical.
  - `envelope_loads_kwh.hvac_heating_kwh` 10049.83381 to 10053.16997 kWh,
    `duct_loss_kwh` 2161.07813 to 2161.81737 kWh, `infiltration_kwh`
    -297.77708 to -297.74528 kWh, `internal_mass_kwh` 448.87127 to
    448.91856 kWh, `opaque_conduction_kwh` -4566.38075 to -4566.00359 kWh,
    `ventilation_kwh` -2802.97717 to -2802.84635 kWh,
    `window_conduction_kwh` -3067.50876 to -3067.35810 kWh, and
    `hvac_cooling_kwh` 352.44000767973097 to 352.4400076797321 kWh.
  - `total_energy_kwh.gross_consumption_kwh` and `net_energy_kwh`
    11217.67385 to 11215.02910 kWh, with per-end-use cooling
    374.2506415313474 to 374.2506415313479 kWh, heating 4989.68566 to
    4991.80267 kWh, and water heating 1043.83987 to 1039.07812 kWh.
  - `peak_power_kw.per_end_use.water_heating` 4501.0 to 662.76829 W (the
    widened domain avoids a 4500 W backup element kick-in that fired under
    the legacy 5.0 C clamp), `hvac_heating` 7680.69586 to 7682.61545 W,
    and `hvac_cooling` 1048.1906215238128 to 1048.1906215238184 W;
    `grid_interaction_metrics.peak_import_kw` and
    `peak_power_kw.rolling.peak_15min_kw` both move 8.778885388582 to
    8.778885388611 kW, `peak_power_kw.rolling.peak_30min_kw` moves
    7.681835354252 to 7.681835354284 kW, and
    `peak_power_kw.rolling.peak_60min_kw` moves 7.050908011004 to
    6.901350812554 kW.

  Eleven frame columns re-capture: `Total Electric Power (kW)`,
  `Total Reactive Power (kVAR)`, `Temperature - Indoor (C)`,
  `ASHP Heater Electric Power (kW)`, `ASHP Cooler Electric Power (kW)`,
  `Heat Pump Water Heater Electric Power (kW)`,
  `HVAC Heating End Use Electric Power (kW)`,
  `HVAC Cooling End Use Electric Power (kW)`,
  `Water Heating End Use Electric Power (kW)`,
  `Temperature - Attic (C)` and `Unmet HVAC Load (C)`. The warm-up still
  converges in 2 days, `resolved` stays bitwise identical, and only the
  `energy_closure` totals in `health` follow the end-use shifts.

  The other eleven manifests stay bitwise identical: `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly`,
  `month_boundary_billing_3600s`, `leap_year_february_900s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`. The latter three carry
  the year-round wet-bulb consumer in these windows but never leave the
  legacy `(5.0, 45.0)` C domain, and the eight without a heat pump water
  heater never read the changed bounds at all, so both fixes evaluate
  identically on them.

- 2026-12-14: HPXML `<Overhangs>` on vertical windows now shade the
  plane-of-array shortwave irradiance and the window exterior longwave sky
  view (the exact 2D infinite-width beam fraction and the rationalized
  Hottel sky-dome factor), composed in the single hoisted solar projection
  pass and consumed directly by the thermal solver and both cooling
  design-day autosizing loops. OCHRE models no overhangs, so the eleven
  overhung golden manifests are re-captured and the overhang-free
  `der_pv_battery_900s` stays bitwise identical to `4f50ea18d`. Window
  transmitted solar falls in every metrics-bearing overhung
  home (`consumer_shape_900s` 3162.75 to 2594.27 kWh, `full_year_hourly`
  1492.07 to 1347.02 kWh, `full_year_900s_dst` 1493.27 to 1345.83 kWh,
  `der_pv_battery_ev_900s` 32.13 to 28.71 kWh,
  `economizer_shoulder_season` 68.74 to 62.67 kWh,
  `leap_year_february_900s` 11.86 to 10.57 kWh,
  `month_boundary_billing_3600s` 52.94 to 51.17 kWh, `weather_wrap_900s`
  9.92 to 9.63 kWh, `fleet_mixed_offset` 81.42/42.46/36.41 to
  74.27/39.80/34.00 kWh, `fleet_same_offset_300s` 13.95/23.17/15.49 to
  12.16/20.86/13.53 kWh, `resstock_2025_fleet` aggregate digest), cooling
  loads fall or stay zero and heating loads rise as the zones lose passive
  solar (`consumer_shape_900s` cooling 3822.55 to 3497.48 kWh and
  heating 1529.00 to 1611.42 kWh; `full_year_hourly` cooling 548.93 to
  492.93 kWh and heating 7921.04 to 8003.63 kWh; `full_year_900s_dst`
  cooling 405.39 to 352.44 kWh and heating 9948.01 to 10049.83 kWh). The
  OCHRE parity corpus (13 fixtures) passes unchanged, and the OCHRE 48 h
  thermal trace records move with the deliberate divergence (window-solar
  mean ratio 0.9885 to 0.7393). The `cz4a_ashp_hpwh` fixture's pinned
  per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same cause: all 60 rows of the midnight hour move as the window
  exterior longwave sees less sky, zone 1 warming by `0.0001` to `0.0007` C
  and, on the 52 rows whose printed gain changes, its sensible gain falling
  by `2.4` to `9.2` W. See `docs/alignment/DIVERGENCES.md` D-045.

- 2026-12-14: seasonal HVAC COP metrics gain low-load and minimum-runtime
  guards. The metrics calculator now counts the timesteps on which each
  HVAC side actually delivered thermal power, and `finish()` reports
  `efficiency.hvac_heating_runtime_fraction` and
  `efficiency.hvac_cooling_runtime_fraction` (delivered steps over total
  rows), a guarded `efficiency.hvac_heating_cop` and
  `efficiency.hvac_cooling_cop` (each suppressed to null when the side's
  runtime fraction falls below the config's
  `metrics_min_hvac_runtime_fraction` or its delivered energy falls below
  `metrics_min_hvac_delivered_j`), and
  `efficiency.hvac_cooling_seasonal_eer` (the guarded cooling COP times
  3.412141633 BTU/h per W, null whenever the cooling COP is null). All
  eleven metrics-bearing manifests are re-captured:
  `consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_hourly`,
  `full_year_900s_dst`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, and `weather_wrap_900s`. Every one gains
  the three new keys; `products`, `resolved`, `health`, and every
  non-`efficiency.*` metrics field stay bitwise identical, with only
  `git_head` metadata otherwise moving. Five manifests (six homes) with
  zero delivered cooling but positive standby cooling electric draw move
  `efficiency.hvac_cooling_cop` from `0.0` to null, each with
  `hvac_cooling_seasonal_eer` null and `hvac_cooling_runtime_fraction`
  0.0: `der_pv_battery_900s` (0.0375 kWh standby draw),
  `fleet_mixed_offset` homes 1 and 2 (7.5 and 5.65 kWh; home 0 keeps its
  previous null COP with zero draw), `leap_year_february_900s` (4.3 kWh),
  `month_boundary_billing_3600s` (14.4 kWh), and `weather_wrap_900s`
  (4.8 kWh). No other COP moves: every previously non-null COP has
  delivered energy above the 1.0 kWh guard and runtime fraction at least
  0.01 (the lowest non-null cooling fraction is 0.0465 on
  `full_year_900s_dst`; the lowest heating fraction behind a non-null COP
  is 0.0729 on `der_pv_battery_ev_900s`). Previously null COPs stay null,
  including `der_pv_battery_900s` heating with zero delivered heating and
  `fleet_mixed_offset` home 0 cooling with zero electric draw.
  `resstock_2025_fleet` carries `metrics = []` and does not move.

- 2026-12-14: the psychrometric inversions and the DX coil's apparatus
  dew point solves are exact. Dew point, wet bulb from humidity ratio,
  the coil SHR's saturated-enthalpy residual and the coil bypass
  factor's humidity-ratio residual now solve by a certified safeguarded
  Newton solver with analytic saturation derivatives to a `1e-10 C` root
  tolerance, replacing a `0.01 C` bisection in the dew point and wet
  bulb inversions, a 50-iteration secant/perturbation coil SHR solve
  seeded at the entering dew point with a 1e-5 relative-step tolerance,
  and a 100-iteration coil bypass-factor solve seeded at the outlet dew
  point with a 1e-3 relative-residual tolerance. The coil solver
  certifies its bracket on the liquid saturation branch first and the
  ice branch second, and fails closed on an uncertified triple-point
  slit; non-finite or out-of-range inputs, entering air at or above its
  saturation temperature, and singular coil states raise equipment
  errors where the legacy loops could stall or silently return an
  approximate value. Seven manifests with a cooling coil that solves a
  root in their window re-capture: the cooling metrics move at the old
  tolerance's scale and the heating, water heating and envelope columns
  move in their last digits as second-order conditioned-zone coupling.
  `leap_year_february_900s` and `weather_wrap_900s` deliver no cooling
  energy in their windows; their water heating moves because the heat
  pump water heater reads the zone wet bulb every step for its COP and
  capacity curves, so the exact wet bulb inversion reaches their
  trajectories directly, and the heating and envelope columns follow as
  second-order coupling.

  `consumer_shape_900s` moves `envelope_loads_kwh.hvac_cooling_kwh`
  3822.50 to 3822.55 kWh with `total_energy_kwh.per_end_use.hvac_cooling`
  1576.84 to 1576.55 kWh, `efficiency.hvac_cooling_cop` 2.42415 to
  2.42463 and `total_energy_kwh.gross_consumption_kwh` 12351.06 to
  12350.77 kWh; its heating end use stays 54.8928740 kWh through seven
  decimals. `full_year_hourly` moves
  `envelope_loads_kwh.hvac_cooling_kwh` 548.90 to 548.93 kWh with
  per-end-use cooling 468.21 to 468.19 kWh, cooling COP 1.17234 to
  1.17246 and gross 9199.17 to 9199.15 kWh. The DST `full_year_900s_dst`
  moves `envelope_loads_kwh.hvac_cooling_kwh` 402.58 to 405.39 kWh and
  `envelope_loads_kwh.hvac_heating_kwh` 9944.15 to 9948.01 kWh, with
  per-end-use cooling 393.92 to 394.86 kWh, per-end-use heating 4942.16
  to 4944.95 kWh, cooling COP 1.02199 to 1.02667, water heating 1043.16
  to 1042.17 kWh, gross 11189.13 to 11191.87 kWh, `comfort_hours` 8571.0
  to 8570.25 h and `unmet_load_hours` 189.0 to 189.75 h; its warm-up
  still converges in 2 days. `der_pv_battery_ev_900s` moves per-end-use
  cooling 7.10698 to 7.10748 kWh with cooling COP 2.69726 to 2.69703;
  `economizer_shoulder_season` moves
  `envelope_loads_kwh.hvac_cooling_kwh` 20.20879 to 20.20900 kWh with
  per-end-use cooling 14.47877 to 14.47866 kWh and cooling COP 1.39575
  to 1.39578. `fleet_same_offset_300s` moves its three homes'
  per-end-use cooling 1.6116 to 1.6114, 8.7685 to 8.7684 and 4.4822 to
  4.4819 kWh with per-end-use heating unchanged through five decimals.
  `leap_year_february_900s` moves
  `envelope_loads_kwh.hvac_heating_kwh` 190.53028 to 190.53056 kWh and
  `total_energy_kwh.per_end_use.water_heating` 13.741910 to 13.741971
  kWh with heating COP 2.08677571 to 2.08677577; `weather_wrap_900s`
  moves `envelope_loads_kwh.hvac_heating_kwh` 284.41178 to 284.41187 kWh
  and `total_energy_kwh.per_end_use.water_heating` 12.599872 to
  12.599987 kWh. `resstock_2025_fleet` carries no metrics rows; its
  aggregate frame's `Total Electric Power (kW)`, `Total Reactive Power
  (kVAR)`, `Temperature - Indoor (C)`, `Room AC Electric Power (kW)`,
  `Heat Pump Water Heater Electric Power (kW)`, `HVAC Cooling End Use
  Electric Power (kW)`, `Water Heating End Use Electric Power (kW)` and
  `Unmet HVAC Load (C)` columns move while its `covered_weight`,
  `fleet_report` and `homes` products stay bitwise identical.

  Three manifests stay bitwise identical: `der_pv_battery_900s`,
  `fleet_mixed_offset` and `month_boundary_billing_3600s`. Every home in
  their windows delivers zero cooling energy (cooling COP 0.0 or absent
  when no cooling ran), so the coil solver never solves a root, and none
  carries a heat pump water heater, the year-round wet bulb consumer;
  the remaining equipment consumers of the changed roots (the
  economizer's dew point lockout, the coil entering wet bulb behind the
  cooling coil, the ambient-air evaporator, and the reverse-cycle
  defrost inlet) never run in these windows, and no captured column
  records a changed root.

- 2026-12-14: HVAC control now commits once per timestep. The new
  `Equipment::prepare_control` hook resolves only the current step's
  schedule setpoints for the thermal solver's pre-dispatch target, and the
  committing `update_control` pass runs once in Step 2a instead of twice.
  The duplicate pass had double-counted the thermostat cross-tier deadband
  diagnostics, so `economizer_shoulder_season` moves
  `health.cross_tier_deadband_events` 2688 to 1344. The other eleven
  manifests are bitwise identical: `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_900s_dst`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, and `weather_wrap_900s`. The same split lets an
  actor's transient `LoadFraction` reach the heat pump in the step it is
  dispatched and fixes the two-speed cooling wrong-way speed check, neither
  of which moves a golden manifest.

- 2026-12-14: `RunMetrics.comfort_hours` and `RunMetrics.unmet_load_hours`
  now measure the run's real thermostat band, and the v2 `"Unmet HVAC Load
  (C)"` column is populated. Both were previously `null`: the calculator
  looked up four column names HARES never emits (`"HVAC Heating Setpoint
  (C)"`, `"HVAC Cooling Setpoint (C)"`, `"Setpoint Deadband (C)"`,
  `"Deadband (C)"`), required both a heating and a cooling axis, fell back
  to the Ground and Attic temperatures when the indoor zone was absent, and
  gated the unmet hours on a rated-capacity telemetry key nothing
  publishes. The setpoint plan therefore never resolved, so both metrics
  stayed `null` on every real run; the unmet hours would have read `0.0`
  even had it resolved, because the capacity gate never fired. The metrics
  now read the emitted scheduled and runtime setpoint chain per axis
  (`Runtime` wins over `Scheduled` when written, a valid `0.0 C` override is
  a real bound, the disabled `-999.0`/`+999.0` sentinels switch an axis
  off, a null unserved axis beside a valid one is not partial, and a
  non-finite runtime marks the row partial without falling back), the exact
  `"Temperature - Indoor (C)"` zone, and the config deadband or its `1.0 C`
  default; the capacity gate is gone, so a home that cannot meet its band
  reports the full signed gap. `rows_with_partial_setpoint_data_fraction`
  reports the share of rows carrying non-finite setpoint data (every
  manifest's rows read `0.0`). All twelve manifests are re-captured. The
  eleven metrics-bearing manifests move from null to non-null comfort and
  unmet hours: `consumer_shape_900s` 8620.25 and 139.75 h over 8760 h,
  `full_year_hourly` 7761.0 and 999.0 h, the DST `full_year_900s_dst`
  8571.0 and 189.0 h, `month_boundary_billing_3600s` 254.0 and 34.0 h,
  `economizer_shoulder_season` 97.5 and 238.5 h, `leap_year_february_900s`
  93.75 and 2.25 h, `weather_wrap_900s` 93.25 and 2.75 h,
  `der_pv_battery_900s` 168.0 and 0.0 h, `der_pv_battery_ev_900s` 161.75
  and 6.25 h, `fleet_mixed_offset` 168.0/165.0/168.0 and 0.0/3.0/0.0 h
  across its three homes, and `fleet_same_offset_300s`
  44.9167/25.1667/35.9167 and 3.0833/22.8333/12.0833 h. Every dwelling
  manifest's frame product and every fleet manifest's `aggregate` and
  `covered_weight` products gain values in the `"Unmet HVAC Load (C)"`
  column, and `economizer_shoulder_season`'s verbosity-8 frame additionally
  moves its `"Scheduled Cooling Setpoint (C)"`, `"Runtime Heating Setpoint
  (C)"` and `"Runtime Cooling Setpoint (C)"` cells, because each axis now
  binds to its own thermostat's setpoint state (the AC override's cooling
  setpoint) instead of reading all four from one unit's telemetry. Control
  shortcuts that suppress delivery still resolve the current schedule row
  rather than reusing the preceding step's tier (including
  `fleet_mixed_offset`'s `bldg0000004` weekend cooling schedule step during
  the compressor's outdoor-temperature lockout), and schedule-based demand
  response composes its offset only after that current row is resolved. The
  `resstock_2025_fleet` manifest keeps `metrics = []` while its `aggregate`
  and `covered_weight` products gain values in the `"Unmet HVAC Load (C)"`
  column. No physics, energy, power, or health column moves on any manifest.

- 2026-12-14: storage water heaters partition the configured `ua_w_per_k`
  between the side walls and the two end caps instead of adding end-cap
  conductance on top, `GasWH` classifies `skin_loss_fraction` from the raw
  EF/UEF and emits signed post-step jacket heat through a single
  `tk::SKIN_LOSS_W` writer, and coarse-step `ResistanceWH` sizes its ideal
  capacity against `effective_setpoint_c`. Every storage water heater now
  conducts less heat to its surroundings, and the corrected gas fraction
  delivers less jacket heat to the zone, so the tank coupling shifts every
  fixture. All twelve manifests move and are re-captured; none stays bitwise
  identical. `consumer_shape_900s` moves
  `envelope_loads_kwh.hvac_cooling_kwh` 3825.81 to 3822.50 kWh and
  `hvac_heating_kwh` 1527.13 to 1529.00 kWh with gross consumption 12351.92
  to 12351.06 kWh; `der_pv_battery_900s` moves water heating 42.22 to 41.59
  kWh, gross 159.07 to 158.45 kWh and peak water heating 1297.37 to 1295.06
  W; `der_pv_battery_ev_900s` moves water heating 55.46 to 54.29 kWh, gross
  231.76 to 230.70 kWh and peak water heating 1601.63 to 1597.15 W, while
  its `health.warmup.Ran` state improves from `converged: false, days_run:
  25` to `converged: true, days_run: 5`; `economizer_shoulder_season` moves
  water heating 126.40 to 123.99 kWh, gross 347.03 to 344.66 kWh and peak
  water heating 2218.86 to 2214.40 W; `full_year_900s_dst` moves water
  heating 1075.26 to 1043.16 kWh, heating load 9904.34 to 9944.15 kWh
  (electric heating 4924.97 to 4942.16 kWh) and gross 11203.45 to 11189.13
  kWh, while its `health.warmup.Ran` converges faster (`days_run` 4 to 2,
  `converged: true`); `full_year_hourly` moves water heating 3563.13 to
  3560.87 kWh, heating load 7919.91 to 7921.04 kWh (electric heating 360.15
  to 360.20 kWh) and gross 9201.48 to 9199.17 kWh;
  `leap_year_february_900s` moves water heating 13.89 to 13.74 kWh, heating
  load 190.20 to 190.53 kWh (electric heating 90.95 to 91.30 kWh), gross
  162.58 to 162.78 kWh and peak water heating 592.97 to 591.72 W;
  `month_boundary_billing_3600s` moves water heating 135.88 to 135.42 kWh,
  heating load 649.96 to 650.36 kWh and gross 356.86 to 356.42 kWh with its
  `energy_charge_usd`, `net_bill_usd`, `peak_demand_kw` and
  `total_import_kwh` billing columns; `weather_wrap_900s` moves water
  heating 12.89 to 12.60 kWh, heating load 282.62 to 284.41 kWh (electric
  heating 162.60 to 163.75 kWh), gross 231.93 to 232.80 kWh and peak water
  heating 581.83 to 581.81 W, while its `health.warmup.Ran` state improves
  from `converged: false, days_run: 25` to `converged: true, days_run: 2`;
  `fleet_mixed_offset` moves its electric-water-heater `bldg0000004` home's
  water heating 23.26 to 27.22 kWh with gross 189.88 to 193.84 kWh (a
  mid-week coarse-step draw-recovery timing shift from the lower tank UA),
  its `bldg0000002` home heating load 876.09 to 880.78 kWh and its
  `bldg0176227` home heating load 57.52 to 57.59 kWh, with 10 `aggregate`
  columns and both `homes` columns (`total_energy_kwh`, `peak_power_kw`);
  `fleet_same_offset_300s` moves all three homes' heating and cooling with
  10 `aggregate` columns and both `homes` columns; `resstock_2025_fleet`
  moves only four `aggregate` columns (`Total Electric Power (kW)`,
  `Total Reactive Power (kVAR)`, `Heat Pump Water Heater Electric Power
  (kW)` and `Water Heating End Use Electric Power (kW)`) while its `homes`,
  `fleet_report` and `covered_weight` products stay bitwise identical. The
  `cz4a_ashp_hpwh` per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same cause (zone-1 sensible gain falls 365.2 to 351.4 W at step
  0). The listed values are representative principal movements; other HVAC
  and envelope metrics also shift as second-order conditioned-zone coupling
  effects.

- 2026-12-14: HPXML duct leakage is now charged exactly once. The
  ASHRAE 152 DSE path already folds the fan-on infiltration interaction
  into its load factor for both `Percent` and `CFM25` ducts, so
  `build_default_solvers` no longer aggregates `Percent` leakage into the
  thermal solver's dynamic `supply_duct_leakage_m3_s` and
  `return_duct_leakage_m3_s` fields; an HPXML-built dwelling leaves both
  at `0.0`. The duplicate dynamic term was a second, fan-gated
  infiltration charge. All nine `Percent`-ducted manifests' heating draw
  falls, while their net infiltration load shifts by fixture:
  `consumer_shape_900s` moves heating 1529.75 to 1527.13 kWh, cooling
  3826.13 to 3825.81 kWh, `duct_loss_kwh` -283.89 to -284.35 kWh and
  `infiltration_kwh` -2311.63 to -2308.49 kWh; `full_year_hourly` moves
  heating 7920.46 to 7919.91 kWh, cooling 549.072 to 549.067 kWh and
  `infiltration_kwh` -313.21 to -311.92 kWh; `full_year_900s_dst` moves
  heating 9908.08 to 9904.34 kWh, cooling 403.605 to 403.596 kWh and
  `infiltration_kwh` -300.55 to -298.93 kWh;
  `month_boundary_billing_3600s` moves heating 650.01 to 649.96 kWh and
  `infiltration_kwh` -27.51 to -27.38 kWh, and its `billing` product's
  `energy_charge_usd`, `net_bill_usd`, `peak_demand_kw` and
  `total_import_kwh` columns move with it; `weather_wrap_900s` moves
  heating 282.66 to 282.62 kWh and `infiltration_kwh` -10.54 to -10.48
  kWh; `leap_year_february_900s` moves heating 190.21 to 190.20 kWh and
  `infiltration_kwh` -4.16 to -4.13 kWh; `economizer_shoulder_season`
  moves heating 216.14 to 216.12 kWh, cooling 20.492 to 20.494 kWh and
  `infiltration_kwh` -8.24 to -8.21 kWh; `der_pv_battery_ev_900s` moves
  heating 7.0318 to 7.0316 kWh, cooling 19.5596 to 19.5589 kWh and
  `infiltration_kwh` -0.5431 to -0.5438 kWh; `fleet_mixed_offset` moves
  its `bldg0176227` home's heating 57.58 to 57.52 kWh, `duct_loss_kwh`
  11.05 to 11.04 kWh and `infiltration_kwh` -61.12 to -61.00 kWh (its
  `bldg0000002` and `bldg0000004` homes are unchanged). Three manifests
  are bitwise identical: `der_pv_battery_900s` declares `CFM25` leakage,
  `fleet_same_offset_300s` models no ducts, and `resstock_2025_fleet`'s
  sole ok home has no ducts. The `cz4a_ashp_hpwh` fixture's pinned
  per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is
  re-captured with the same cause (53 of its 60 data rows move).

- 2026-12-14: single-speed air-source heat pumps now convert their
  seasonal `HSPF` to the 47 F gross rated compressor `COP` through the
  OpenStudio-HPXML regression (`COP_47 = 0.0353*HSPF^2 + 0.0331*HSPF +
  0.9447`, fail-closed on a non-finite or non-positive `HSPF`/`HSPF2`),
  and in coarse-timestep ideal mode the backup electric resistance fills
  the exact residual after heat-pump capacity and indoor fan heat instead
  of firing its full rated capacity. The first fix lowers the compressor
  electric draw of every single-speed air-source heat pump; the second
  removes the ideal-mode 15-minute square-wave backup spikes (the peak
  HVAC draw falls with it) and holds neutral `runtime_fraction = 0.0` and
  `cop = None` in ER-only operation. Five manifests carry a single-speed
  air-source heat pump and are re-captured. `full_year_900s_dst` moves
  `efficiency.hvac_heating_cop` 1.36 to 2.01,
  `total_energy_kwh.gross_consumption_kwh` 13560.83 to 11206.67 kWh and
  `total_energy_kwh.per_end_use.hvac_heating` 7275.75 to 4927.15 kWh,
  with `peak_power_kw.per_end_use.hvac_heating` 19357.14 to 7669.86 W;
  `weather_wrap_900s` moves the run COP 1.19 to 1.74, gross 308.29 to
  231.95 kWh and heating 238.96 to 162.62 kWh, peak heating 19272.07 to
  5676.54 W; `leap_year_february_900s` moves the run COP 1.42 to 2.09,
  gross 205.61 to 162.59 kWh and heating 133.99 to 90.96 kWh, peak
  heating 7143.68 to 4899.39 W; `der_pv_battery_ev_900s` moves the run
  COP 1.52 to 2.26, gross 233.28 to 231.76 kWh and heating 4.63 to 3.10
  kWh, peak heating 1955.18 to 1314.98 W; `fleet_mixed_offset` home 1
  (the only home with a heat pump) moves the run COP 1.38 to 1.97,
  gross 205.05 to 189.88 kWh and heating 50.83 to 35.67 kWh, peak
  heating 4730.00 to 2502.89 W. The other seven manifests are bitwise
  identical: `consumer_shape_900s`, `der_pv_battery_900s`,
  `economizer_shoulder_season`, `fleet_same_offset_300s`,
  `full_year_hourly`, `month_boundary_billing_3600s`, and
  `resstock_2025_fleet`. The `cz4a_ashp_hpwh` per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is also
  re-captured: rows 7-59 move only `electrical_net_w` and
  `electrical_net_var` with the lower compressor draw; every other cell is
  unchanged.

- 2026-12-13: the engine now honors HPXML `<DSTObserved>` and the
  `daylight_saving` config mode unconditionally: a home declaring
  `<DSTObserved>true</DSTObserved>` reads its synthetic annual schedules,
  thermostats, time windows, monthly multipliers, time-of-day actors,
  battery management, EV charging and water-heater draw tracking through
  local civil time, shifted one hour inside its daylight-saving window,
  while weather, solar, water mains, report timestamps and the RL clock
  stay on standard time (the legacy `-F dst` civil-ordinal shift of solar
  and mains is repaired to standard time and the forcing table is shared
  across daylight-saving rules). Five manifests whose runs cross a
  daylight-saving window are re-captured: `consumer_shape_900s` moves
  `total_energy_kwh.per_end_use.hvac_cooling` 1564.56 to 1577.95 kWh,
  `hvac_heating` 54.70 to 54.92 kWh and `gross_consumption_kwh` 12338.90
  to 12352.20 kWh, with `peak_power_kw.per_end_use.hvac_cooling` 2208.28
  to 2351.86 W; `full_year_hourly` moves cooling 464.25 to 468.31 kWh,
  heating 358.65 to 360.17 kWh, water heating 3564.46 to 3563.13 kWh and
  gross 9197.26 to 9201.51 kWh, with peak cooling 890.28 to 855.49 W;
  `der_pv_battery_ev_900s` moves cooling 6.98 to 7.25 kWh, heating 3.84
  to 4.63 kWh, water heating 55.56 to 55.46 kWh, the EV 82.17 to 81.75
  kWh and gross 232.85 to 233.28 kWh, with peak import 12.89 to 12.75 kW;
  `economizer_shoulder_season` moves cooling 13.58 to 14.53 kWh, heating
  9.54 to 9.83 kWh, water heating 126.26 to 126.40 kWh and gross
  345.66 to 347.04 kWh, with peak cooling 1063.93 to 1395.75 W; the DST
  `full_year_900s_dst` moves cooling 389.44 to 393.33 kWh, heating
  7255.88 to 7275.75 kWh, water heating 1080.50 to 1081.86 kWh and gross
  13535.72 to 13560.83 kWh, with peak cooling 1225.09 to 1054.11 W. The
  other seven manifests (`der_pv_battery_900s`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet` and
  `weather_wrap_900s`) compare bitwise identical: none has an active
  daylight-saving rule crossing its simulation window.

- 2026-12-13: four heating-HVAC corrections re-baseline the furnaces,
  boilers and electric resistance heaters. Electric resistance
  efficiency now resolves to `eir = 1.0 / eta`; the three electric
  builders had stored the efficiency itself as the EIR, so a unit with
  `eta < 1.0` drew less electricity than the heat it delivered, and a
  non-finite or out-of-domain value now fails closed. A Python
  resistance spec carries the direct `eir` instead of rewriting it as
  `heating_efficiency`, and an autosize rebuild preserves the caller's
  `eir`. A furnace now carries its specific fan power in SI
  (`fan_power_w_per_m3_s`), so HPXML `<extension><FanPowerWattsPerCFM>`
  reaches the model instead of collapsing to the `0.365 W/CFM` default,
  and an `<ElectricAuxiliaryEnergy>` average divides by `2080 h`
  (ANSI/RESNET/ICC 301-2019 4.4.6) instead of `8760 h`, raising an
  EAE-derived fan 4.21 times. A gas furnace and a gas boiler carry their
  typed combustion `fuel_type` on the descriptor, the fuel port and
  `CoreOutput` instead of hardcoding natural gas. In continuous mode,
  both boilers scale the circulation pump by the step's duty (`duty` for
  the electric boiler, `plr` for the gas boiler) instead of drawing the
  full rated pump whenever heat flows; discrete cycling remains full-on
  or off. Pump electricity therefore tracks the delivered heat in the
  continuous regime without changing the contactor's discrete behavior.

  Six manifests move. The three `cz2a` gas-furnace dwellings (a
  `0.375 W/CFM` fan where the old code used the `0.365` default) raise
  the furnace electric draw about 2.7 percent: `full_year_hourly` moves
  `total_energy_kwh.per_end_use.hvac_heating` 349.36 to 358.65 kWh with
  `efficiency.hvac_heating_cop` 22.571 to 21.991, delivered
  `envelope_loads_kwh.hvac_heating_kwh` 7885.56 to 7886.96 kWh and
  `total_energy_kwh.gross_consumption_kwh` 9187.98 to 9197.26 kWh;
  `month_boundary_billing_3600s` moves the same column 28.79 to
  29.56 kWh with the same COP and gross 356.10 to 356.86 kWh, and its
  `billing` frame's `energy_charge_usd`, `net_bill_usd`,
  `peak_demand_kw` and `total_import_kwh` follow;
  `economizer_shoulder_season` moves 9.29 to 9.54 kWh with gross
  345.41 to 345.66 kWh. `consumer_shape_900s` (a `0.5 W/CFM` furnace
  fan, about 37 percent above the default) moves
  `total_energy_kwh.per_end_use.hvac_heating` 40.24 to 54.70 kWh with
  `efficiency.hvac_heating_cop` 37.846 to 27.854 and gross 12324.44 to
  12338.90 kWh. `fleet_mixed_offset` moves its boiler home (bldg 2,
  `ElectricAuxiliaryEnergy` 220 kWh/yr)
  `total_energy_kwh.per_end_use.hvac_heating` 17.769 to 8.347 kWh with
  `efficiency.hvac_heating_cop` 48.784 to 104.963, and its furnace home
  (bldg 176227, `0.5 W/CFM`) 1.520 to 2.067 kWh with COP 37.846 to
  27.854, while its air-source heat-pump home is unchanged.
  `fleet_same_offset_300s` is three of the same boiler home: the three
  homes move `total_energy_kwh.per_end_use.hvac_heating`
  2.521/1.534/1.895 to 0.327/0.281/0.232 kWh and
  `efficiency.hvac_heating_cop` 12.771/18.461/12.038 to 104.963.
  Delivered heating rises slightly in every case: added furnace fan heat
  reaches the zone directly, while reduced boiler pump heat changes the
  thermostat's burner operation and the resulting delivered heat.

  Six manifests stay bitwise identical: `resstock_2025_fleet` (only its
  100 percent efficient electric-baseboard home reaches the fleet
  aggregate, while its shared-heating boiler and gas-furnace homes are
  degraded and fold no periods, so `eir = 1.0 / 1.0` leaves the
  aggregate unchanged), `der_pv_battery_900s` (declares a gas furnace
  with neither `FanPowerWattsPerCFM` nor `ElectricAuxiliaryEnergy`, so
  its fan keeps the default specific power and its fuel stays natural
  gas), and `der_pv_battery_ev_900s`, `full_year_900s_dst`,
  `leap_year_february_900s` and `weather_wrap_900s` (air-source heat
  pumps whose electric resistance backup is 100 percent efficient, so
  `1.0 / 1.0` leaves their EIR unchanged).

- 2026-12-13: the DX cooling coil now evaluates its steady full-on SHR at
  the stage bracket's full-on capacity and matching airflow instead of the
  part-load-scaled delivered capacity, a fractional multi-speed bracket
  blends the low and high stage SHRs linearly, and a zero delivered
  capacity skips the coil solver. Humid coils now remove latent heat at
  part load rather than collapsing to a dry coil, so cooling runs longer
  and the cooling electric end use rises while the thermal cooling load
  shifts. Seven cooling-active manifests are re-captured.
  `consumer_shape_900s` moves `envelope_loads_kwh.hvac_cooling_kwh`
  3827.38 to 3803.93 kWh and `envelope_loads_kwh.duct_loss_kwh` -285.38
  to -281.84 kWh, with `total_energy_kwh.per_end_use.hvac_cooling`
  1409.19 to 1564.56 kWh, `efficiency.hvac_cooling_cop` 2.716 to 2.431
  and `total_energy_kwh.gross_consumption_kwh` 12169.07 to 12324.44 kWh.
  `full_year_hourly` moves cooling 553.54 to 538.90 kWh and duct loss
  1953.77 to 1957.06 kWh, with per-end-use cooling 453.53 to 464.25 kWh,
  COP 1.221 to 1.161 and gross 9177.38 to 9187.98 kWh. The DST
  `full_year_900s_dst` moves cooling 396.88 to 392.03 kWh and heating
  9880.59 to 9884.35 kWh, with per-end-use cooling 382.32 to 389.44
  kWh, COP 1.038 to 1.007, water heating 1080.49 to 1080.50 kWh and
  gross 13526.16 to 13535.72 kWh. `der_pv_battery_ev_900s` moves cooling
  19.00 to 18.84 kWh with per-end-use cooling 6.72 to 6.98 kWh and COP
  2.827 to 2.698; `economizer_shoulder_season` moves cooling 16.324 to
  16.291 kWh with per-end-use cooling 13.561 to 13.577 kWh and COP 1.204
  to 1.200; `fleet_same_offset_300s` moves its three Room-AC homes'
  per-end-use cooling 1.677 to 1.689, 8.861 to 8.862 and 4.592 to 4.621
  kWh. `resstock_2025_fleet` carries no metrics rows; its aggregate
  frame's `Total Electric Power (kW)`, `Total Reactive Power (kVAR)`,
  `Temperature - Indoor (C)`, `Room AC Electric Power (kW)`, `Heat Pump
  Water Heater Electric Power (kW)`, `HVAC Cooling End Use Electric Power
  (kW)` and `Water Heating End Use Electric Power (kW)` columns move
  while its `covered_weight`, `fleet_report` and `homes` products stay
  bitwise identical. The other five manifests are bitwise identical:
  `der_pv_battery_900s`, `fleet_mixed_offset`, `leap_year_february_900s`,
  `month_boundary_billing_3600s` and `weather_wrap_900s`.

- 2026-12-13: the heat pump water heater maps HPXML `<HeatingCapacity>`
  onto its compressor thermal output and `<BackupHeatingCapacity>` onto its
  backup element, autosizes an omitted compressor from the effective rated
  COP (`500 * cop_eff`), senses its COP and capacity curves at the
  condenser-weighted lower-tank temperature from the OCHRE 12-node
  calibration, widens its tank curve domain to `(0.0, 100.0) C`, and gates
  the backup element on the unit having one. Four manifests carry an HPWH
  and are re-captured. `leap_year_february_900s` moves
  `total_energy_kwh.per_end_use.water_heating` 21.19 to 13.89 kWh,
  `total_energy_kwh.gross_consumption_kwh` 211.05 to 205.61 kWh,
  `peak_power_kw.per_end_use.water_heating` 2444.18 to 592.99 W and
  `envelope_loads_kwh.hvac_heating_kwh` 187.21 to 190.21 kWh;
  `weather_wrap_900s` moves water heating 15.47 to 12.89 kWh, gross 311.08
  to 308.29 kWh and peak water heating 2371.22 to 581.83 W with heating
  282.67 to 283.59 kWh. Its warm-up now reaches the 25-day cap without
  converging (a 0.42079 delta C maximum-temperature residual against the
  0.4 tolerance), so the health product records the non-convergence and the
  run proceeds with the documented warning; the DST `full_year_900s_dst`
  moves water heating
  1253.00 to 1080.49 kWh, gross 13607.09 to 13526.16 kWh and peak water
  heating 2378.82 to 4501.00 W, with envelope heating 9747.34 to 9880.59
  kWh and cooling 390.43 to 396.88 kWh; `resstock_2025_fleet` carries no
  metrics rows, and its aggregate frame's `Total Electric Power (kW)`,
  `Total Reactive Power (kVAR)`, `Heat Pump Water Heater Electric Power
  (kW)` and `Water Heating End Use Electric Power (kW)` columns move while
  its `homes`, `fleet_report` and `covered_weight` products stay bitwise
  identical. `leap_year_february_900s`, `weather_wrap_900s` and
  `full_year_900s_dst` move the resolved HPWH compressor capacity from the
  fixed 1725 W default to the autosized `500 * cop_eff` value. The ResStock
  fleet instead carries its explicit HPXML capacity to the compressor as
  1838.4348 W, replacing the same fixed default. The listed values are
  representative principal movements; other HVAC and envelope metrics also
  shift as second-order conditioned-zone coupling effects. The other eight manifests
  (`consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly` and
  `month_boundary_billing_3600s`) compare bitwise identical: none models a
  heat pump water heater.

- 2026-12-13: a slab floor's ground coupling is the ISO 13370:2017
  reduced annual-harmonic model, replacing the legacy F-factor perimeter
  method with the convection-only film subtraction. The legacy path
  computed `r_slab = A / (F2 * P) - 1 / 0.948`, stealing `0.8907
  m2*K/W` from every StarMesh slab, applied the heating-season
  slab-on-grade `F2` to buried basements and crawlspaces, read the
  `12 in. horizontal` ASHRAE 90.1 Table A6.3.1-1 row where the F-factor
  is the `24 in. vertical` one, and drove every slab from the 0.5 m
  shallow ground node. The new model resolves the floor's steady and
  periodic conductance from the floor build-up and edge insulation, emits
  the massless ISO soil outside the real concrete capacitance, and drives
  the ground temperature at the equivalent Kusuda depth `z_eq` on the
  existing ground-temperature cache. The floor's ground conductance drops
  sharply, so the winter heating draw falls and cooling moves in either
  direction by fixture. Ten manifests are re-captured: the full-year
  hourly `full_year_hourly` moves `envelope_loads_kwh.hvac_heating_kwh`
  10585.44 to 7885.91 kWh and `hvac_cooling_kwh` 607.80 to 553.54 kWh;
  the DST `full_year_900s_dst` moves heating 12462.73 to 9747.34 kWh and
  cooling 473.67 to 390.43 kWh; `consumer_shape_900s` moves heating
  1664.37 to 1522.96 kWh and cooling 4082.49 to 3827.38 kWh;
  `der_pv_battery_900s` loses its remaining heating (17.00 to 0.00 kWh,
  `efficiency.hvac_heating_cop` becomes null); `der_pv_battery_ev_900s`
  moves heating 11.76 to 5.76 kWh and cooling 14.77 to 19.00 kWh;
  `economizer_shoulder_season` moves heating 237.46 to 209.73 kWh and
  cooling 13.23 to 16.32 kWh; `leap_year_february_900s` moves heating
  253.86 to 187.21 kWh; `month_boundary_billing_3600s` moves heating
  859.09 to 649.90 kWh; `weather_wrap_900s` moves heating 342.73 to
  282.67 kWh; `fleet_mixed_offset` moves its `bldg0000004` home's heating
  91.00 to 70.19 kWh and its `bldg0176227` home's heating 67.54 to 57.52
  kWh (its `bldg0000002` home is unchanged). Two manifests stay bitwise
  identical: `resstock_2025_fleet` (its slab-bearing building is degraded
  by an unrelated attic warning, and a warned home enters no cell of the
  fleet aggregate, so the aggregate's sole ok slab-free building
  `bldg19694`, with the other two homes degraded, is unchanged) and
  `fleet_same_offset_300s` (its building carries no slab and no
  ground-coupled wall). The `cz4a_ashp_hpwh`
  fixture's pinned per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same cause.

- 2026-12-13: HVAC equipment with a partial `space_fraction`
  (`FractionHeatLoadServed` / `FractionCoolLoadServed`) now scales its
  served thermal and moisture delivery by the same fraction as its metered
  electric and fuel input (First-Law conservation). The air conditioner,
  room AC, heat-pump coolers, and heat-pump heaters had scaled only the
  meter, so at `sf` of the draw they delivered their whole output and the
  delivered output per metered watt was inflated by `1 / sf`. One manifest
  is re-captured: `fleet_same_offset_300s` (three `bldg0000002` homes with
  active Room AC cooling at `sf = 0.4`) moves cooling end-use 0.90 to 1.68
  kWh, 7.64 to 8.86 kWh, and 2.78 to 4.59 kWh, with the run-level cooling
  COP 5.05 to 2.05, 4.79 to 2.00, and 4.93 to 1.99. The other eleven
  manifests are bitwise identical: `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`, `full_year_hourly`,
  `full_year_900s_dst`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`, and
  `weather_wrap_900s`.

- 2026-12-13: the heat pump water heater now draws its domestic hot
  water and reads its mains temperature from the same per-step schedule
  sources as the other storage water heaters, scales its COP curve
  directly rather than re-normalizing it at the reference point, and
  raises the `MutuallyExclusive` backup-element offset to `13.0 C` with a
  latch-to-setpoint handover. Four manifests carry an HPWH and are
  re-captured. `leap_year_february_900s` moves
  `total_energy_kwh.per_end_use.water_heating` 3.22 to 21.19 kWh and
  `total_energy_kwh.gross_consumption_kwh` 226.49 to 255.77 kWh, with
  `peak_power_kw.per_end_use.water_heating` 509.22 to 2444.18 W and
  `envelope_loads_kwh.hvac_heating_kwh` 236.20 to 253.86 kWh (the
  evaporator's cooling effect and the added tank load couple into the
  zone); `weather_wrap_900s` moves water heating 3.21 to 15.47 kWh,
  gross 333.78 to 358.09 kWh and peak water heating 508.14 to 2371.22 W;
  the DST `full_year_900s_dst` moves water heating 278.79 to 1285.01 kWh,
  gross 13885.90 to 15551.71 kWh and peak water heating 581.91 to
  2378.82 W, with cooling 675.48 to 473.67 kWh and heating 11378.72 to
  12462.73 kWh; `resstock_2025_fleet` carries no metrics rows, and its
  aggregate frame's `Total Electric Power (kW)`, `Total Reactive Power
  (kVAR)`, `Heat Pump Water Heater Electric Power (kW)` and `Water
  Heating End Use Electric Power (kW)` columns move while its `homes`,
  `fleet_report` and `covered_weight` products stay bitwise identical.
  The other eight manifests (`consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly` and
  `month_boundary_billing_3600s`) compare bitwise identical: none models
  a heat pump water heater.

- 2026-12-12: HPXML `<DuctLeakage><Units>Percent</Units>` is now read
  as the dimensionless fraction the HPXML schema, OpenStudio-HPXML and
  OCHRE define, instead of being divided by 100. Every
  `Units="Percent"` building previously under-counted its supply and
  return leakage 100 times, which raised the ASHRAE 152 duct
  distribution efficiency toward unity, suppressed duct loss, and reduced
  the duct-imbalance infiltration term. The parser now
  stores the declared fraction verbatim and fails closed on an
  out-of-range value, a missing `<Units>`, `<Value>` or
  `<TotalOrToOutside>`, an unrecognized unit, and a `"total"`-only
  measurement with no paired `"to outside"` reading. Nine manifests are
  re-captured. Eight default-feature manifests move the same way (lower
  DSE, shifted unconditioned `duct_loss_kwh`, higher HVAC input, and the
  conditioning load that follows): `consumer_shape_900s` moves
  `envelope_loads_kwh.duct_loss_kwh` -189.74 to -296.75 kWh with
  `envelope_loads_kwh.hvac_heating_kwh` 1680.96 to 1664.37 kWh and
  `envelope_loads_kwh.hvac_cooling_kwh` 4130.82 to 4082.49 kWh;
  `der_pv_battery_ev_900s` moves net `duct_loss_kwh` -0.25 to -0.15 kWh
  with heating 12.02 to 11.76 kWh and cooling 15.02 to 14.77 kWh;
  `economizer_shoulder_season` moves 32.15 to 59.63 kWh with heating
  241.55 to 237.46 kWh and cooling 14.06 to 13.23 kWh;
  `fleet_mixed_offset` moves home 2 `duct_loss_kwh` 10.34 to 12.96 kWh
  with heating 68.51 to 67.54 kWh; `full_year_hourly` moves 1447.42 to
  2653.79 kWh with heating 10868.75 to 10585.44 kWh and cooling 625.15
  to 607.80 kWh; `leap_year_february_900s` moves 22.76 to 52.34 kWh with
  heating 239.69 to 236.20 kWh; `month_boundary_billing_3600s` moves
  124.40 to 226.76 kWh with heating 881.25 to 859.09 kWh; and
  `weather_wrap_900s` moves 31.50 to 72.46 kWh with heating 331.70 to
  327.02 kWh. The DST manifest `full_year_900s_dst` moves
  `duct_loss_kwh` 1033.56 to 2395.23 kWh with heating 11539.59 to
  11378.72 kWh and cooling 671.54 to 675.48 kWh. Three manifests stay
  bitwise identical: `der_pv_battery_900s` declares `CFM25` leakage,
  `fleet_same_offset_300s` models no ducts, and `resstock_2025_fleet`
  has only one ok home (which has no ducts) while its ducted home is
  degraded, so no ducted home reaches the fleet aggregate. The `cz4a_ashp_hpwh`
  fixture's pinned per-step diagnostics snapshot
  (`crates/hares-core/tests/fixtures/diagnostics_cz4a.csv`) is re-captured
  with the same cause.

- 2026-12-12: window absorbed-inward solar no longer applies the
  inward-flowing fraction `N_i` twice. Standard glazing optics give
  `SHGC = tau + N_i * alpha_sol`, so `SHGC - tau` is already the
  inward-flowing absorbed fraction and the true glass absorptance is
  `(SHGC - tau) / N_i`; `resolve_one_window` had stored
  `(SHGC - tau) * N_i` as the incident absorbed gain, dropping the
  `1 - N_i` share and contradicting cooling autosizing, and
  `window_diffuse_share` had passed `SHGC - tau` into the interior
  diffuse and lighting distribution, which applies `N_i` once more. The
  transmitted-only `envelope_loads_kwh.window_solar_kwh` is unchanged in
  every manifest; the absorbed-inward solar and the window's interior
  back-absorption rise, so cooling rises and heating falls. All twelve
  manifests are re-captured: `full_year_hourly` moves
  `envelope_loads_kwh.hvac_cooling_kwh` 498.83 to 625.15 kWh and
  `hvac_heating_kwh` 11185.64 to 10868.75 kWh (gross 9241.18 to 9271.75
  kWh); `consumer_shape_900s` moves cooling 3854.77 to 4130.82 kWh and
  heating 1819.01 to 1680.96 kWh (gross 12131.34 to 12214.79 kWh); the
  DST `full_year_900s_dst` moves heating 11911.35 to 11539.59 kWh and
  cooling 545.39 to 671.54 kWh (gross 13325.01 to 13144.54 kWh, the
  heating-dominated case where the heating saving outweighs the cooling
  gain); `economizer_shoulder_season` moves heating 261.06 to 241.55
  kWh and cooling 13.51 to 14.06 kWh; `weather_wrap_900s` moves heating
  335.55 to 331.70 kWh; `leap_year_february_900s` moves heating 244.33
  to 239.69 kWh; `month_boundary_billing_3600s` moves heating 899.40 to
  881.25 kWh; `der_pv_battery_900s` moves heating 25.47 to 17.00 kWh
  and `der_pv_battery_ev_900s` moves cooling 9.67 to 15.02 kWh with
  heating 14.86 to 12.02 kWh; the fleets move the same way
  (`fleet_mixed_offset` homes' heating 884.03 to 866.85, 95.88 to 91.00
  and 72.75 to 68.51 kWh; `fleet_same_offset_300s` homes' cooling 2.83
  to 4.55, 33.88 to 36.60 and 10.90 to 13.70 kWh). `resstock_2025_fleet`
  carries no metrics rows; its fleet aggregate frame columns move
  (cooling, indoor temperature and the aggregate power columns). No
  manifest is bitwise identical: every one of the twelve has windows.

- 2026-12-12: a gas storage water heater no longer burns a phantom
  standing pilot when neither a pilot power nor an ignition type is
  configured. The standard HPXML `<WaterHeatingSystem>` and the Python
  `GasWaterHeater` declare neither, and the reference models leave the
  off-cycle pilot at zero (the DOE EF/UEF rating already credits
  standby and pilot energy), so an unconfigured `GasWH` now resolves
  `pilot_power_w = 0.0`; an explicit `ignition_type = "standing pilot"`
  selects 450 Btu/h, an electronic-ignition spelling selects zero, and
  an unrecognized spelling fails closed. The configured pilot also
  cycles off with the burner above the auto-resetting `max_tank_temp_c`
  high limit and routes its uncaptured combustion heat to the central
  flue (`pilot_heat_to_flue_w`) instead of the zone. Three gas-water-
  heater manifests are re-captured: `consumer_shape_900s`,
  `fleet_mixed_offset` and `fleet_same_offset_300s`. Each moves the
  same way: the water heater's gas column moves as the burner replaces
  the removed pilot's tank heat, the zone loses the pilot's phantom
  ambient gain, and the conditioning load follows. `consumer_shape_900s` moves
  `envelope_loads_kwh.hvac_cooling_kwh` 3858.70 to 3854.77 kWh,
  `envelope_loads_kwh.hvac_heating_kwh` 1815.74 to 1819.01 kWh and
  `envelope_loads_kwh.duct_loss_kwh` -140.19 to -139.27 kWh;
  `fleet_mixed_offset` moves home 0's heating 876.67 to 884.03 kWh and
  home 2's heating 72.56 to 72.75 kWh; `fleet_same_offset_300s` moves
  its three homes' heating 33.11 to 33.99, 30.19 to 30.89 and 23.56 to
  24.21 kWh with cooling 3.22 to 2.83, 33.86 to 33.88 and 11.46 to
  10.90 kWh. The other nine manifests (`der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `full_year_900s_dst`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet` and
  `weather_wrap_900s`) compare bitwise identical: the eight non-ResStock
  manifests model no gas storage water heater, and
  `resstock_2025_fleet`'s fleet aggregate is unchanged.

- 2026-12-11: HPXML-built ducted HVAC now deposits its sensible duct
  losses into the modeled unconditioned duct zone instead of discarding
  them. The resolver's `compute_duct_config` had left `duct_zone_id` at
  its default on both the heating and cooling arms, so a gas furnace,
  electric furnace, central air conditioner or air-source heat pump whose
  ducts run through an attic, garage or crawlspace dropped the signed
  `DuctLoss` contribution (the zone ran with `duct_loss_kwh` pinned at
  0.0) while the conditioned zone carried the full delivered load. Both
  arms now carry the resolved zone, so the deposition reaches the duct
  zone on the initial build and on an autosize rebuild. Ten manifests
  move: the nine default fixtures `consumer_shape_900s`,
  `der_pv_battery_900s`, `der_pv_battery_ev_900s`,
  `economizer_shoulder_season`, `fleet_mixed_offset`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s` and
  `weather_wrap_900s`, plus the DST fixture `full_year_900s_dst`. Every
  movement is the same in kind: `envelope_loads_kwh.duct_loss_kwh` moves
  from 0.0 to the signed total deposited into the unconditioned zone over
  the run, and the conditioning load moves with it. `full_year_hourly` moves
  its `duct_loss_kwh` from 0.0 to 1509.71 kWh with its `hvac_heating_kwh`
  11260.87 to 11185.64 kWh and its `hvac_cooling_kwh` 500.73 to 498.83
  kWh; the DST `full_year_900s_dst` moves 0.0 to 1080.58 kWh with heating
  11960.59 to 11911.35 kWh and cooling 547.02 to 545.39 kWh; the smaller
  fixtures move the same way (`der_pv_battery_900s` 0.0 to 6.93 kWh,
  `economizer_shoulder_season` 0.0 to 34.97 kWh with heating 262.42 to
  261.06 kWh, `month_boundary_billing_3600s` 0.0 to 126.96 kWh with
  heating 905.58 to 899.40 kWh, `weather_wrap_900s` 0.0 to 31.87 kWh with
  heating 336.98 to 335.55 kWh, and `fleet_mixed_offset`'s
  `bldg_id = 176227` home 0.0 to 10.95 kWh with heating 75.24 to 72.56
  kWh).
  `consumer_shape_900s` is cooling-dominated and its net annual duct loss
  is negative, 0.0 to -140.19 kWh, with cooling 3956.02 to 3858.70 kWh.
  `fleet_same_offset_300s` and `resstock_2025_fleet` stay bitwise
  identical because no run in either models unconditioned ducted HVAC.
  In the same release the Indoor reporting is corrected:
  `Net Sensible Heat Gain - Indoor (W)` no longer adds the unconditioned
  duct loss, which the solver never injects into the indoor zone, and it
  likewise drops the all-zone jacket-loss diagnostic in favour of the
  indoor-only term, so a garage water heater's jacket loss no longer
  enters the indoor balance. The `Duct Loss Heat Gain - Indoor (W)` frame
  column and `envelope_loads_kwh.duct_loss_kwh` keep carrying the signed
  unconditioned duct-loss total. A custom HVAC configuration that sends
  post-DSE heat to a basement which is also its duct zone now keeps that
  delivery in `HvacHeating` and counts only the actual duct-loss share in
  `DuctLoss`, leaving total zone delivery unchanged. No golden fixture
  uses this merged-zone configuration, so the category correction adds
  no manifest movement.

- 2026-12-11: natural ventilation is solved as a single-zone per-facade
  AirflowNetwork instead of the legacy scalar wind-and-stack estimate.
  Each operable window becomes an aperture with a Swami & Chandra (1988)
  surface-averaged wind-pressure coefficient keyed on the facade's gross
  side ratio, an EnergyPlus `SimpleOpening` buoyancy-plus-wind exchange
  solved to a 1e-12 kg/s mass balance, and a Warren & Parkins (1985)
  10 m-reference single-sided floor combined by `max`. The open area is
  `window_area * fraction_operable * 0.5 * 0.2` (the double-applied 0.67
  is gone) and the aperture height is the parsed overhang distance or the
  OpenStudio-HPXML 4 ft default. Ten manifests are re-captured: the nine
  default ones (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_hourly`,
  `resstock_2025_fleet`, `weather_wrap_900s`) and the DST manifest
  `full_year_900s_dst`. The cooling-season movements are large (the
  consumer shape's `envelope_loads_kwh.hvac_cooling_kwh` 5067.17 to
  3956.02 kWh and its `ventilation_kwh` -191.22 to -1827.35 kWh; the DST
  full year's cooling 538.83 to 547.02 kWh) and the mild-winter movements
  are small: the weather wrap's `hvac_heating_kwh` moves 336.88 to 336.98
  kWh over the two of its 384 steps whose zone is above the 22.778 C
  comfort base at the step's start, and the same-offset fleet's middle home
  (the `G0600650` weather) moves its cooling 34.10 to 33.86 kWh over 37 of
  its 576 steps.
  `leap_year_february_900s` and `month_boundary_billing_3600s` compare
  bitwise identical because neither run's zone crosses the comfort base.
  The `observe`-only natural-ventilation diagnostics are replaced: the
  wind-direction coefficient (`Natural Ventilation Cw (-)`) and wind angle
  (`Natural Ventilation Wind Angle (deg)`) give way to the AFN exchange
  flow, the single-sided floor, the floor-active flag, the zone pressure,
  the mass residual and the iteration count, and the resolved apertures
  and their provenance are readable from `Dwelling.resolved_model()` under
  `natural_ventilation`. See `docs/PHYSICS_DECISIONS.md` and
  `docs/thermal-envelope-solver.md`.

- `<WaterFixture>/<LowFlow>` and `<HotWaterDistribution>` are now read
  from their standard `<Systems>/<WaterHeating>` parent (direct
  `<WaterHeating>` stays as a fallback), so a low-flow fixture and a
  declared piping length or recirculation loop reach the draw instead of
  being silently dropped. One golden was re-captured: `der_pv_battery_900s`,
  whose `base-pv-battery.xml` low-flow shower head and 50 ft piping length
  move `avg_water_draw_l_per_day` from 228.33 L/day (60.32 gal/day) to
  197.19 L/day (52.09 gal/day). The other eleven manifests are bitwise
  identical in the default and DST comparisons.

- `usage_multiplier` is applied exactly once, at the load that draws the
  power, so a schedule-backed load's multiplier reaches its stepped draw
  instead of being dropped on the CSV-column path or squared on the
  pre-scaled path. A column-backed `MELs`/`TV` now scales with its declared
  multiplier (`1.88` for the `bldg0176227` home, `2.42` for `bldg0000002`,
  `2.46` for `bldg0000004`), a `Refrigerator`/`Freezer` applies its
  multiplier once rather than squared, and the non-scheduled appliances
  (`ClothesDryer`, `CookingRange`, `Microwave`) apply `UsageMultiplier` on
  their explicit-energy paths too. The current `Pumps/Pump` HPXML spelling is
  also resolved for pool and hot-tub pumps, so previously omitted pump loads
  now appear. `WaterFixturesUsageMultiplier` is now read
  from its standard `Systems/WaterHeating/extension` parent, so the declared
  hot-water multipliers also reach the draw (`1.1` for `bldg0000002` and
  `bldg0000004`, `1.7` for `bldg0176227`, and `0.7`/`1.0`/`1.2` across the
  `resstock_2025_fleet` homes). Four ResStock-backed goldens were
  re-captured: `consumer_shape_900s`, `fleet_same_offset_300s`,
  `fleet_mixed_offset`, and `resstock_2025_fleet`,
  whose plug loads rise and refrigeration falls by that class (the changed
  internal gains move the heating and cooling loads the other way). The
  other eight manifests are bitwise identical in the default and DST
  comparisons. On the ResStock parity fixture, whose `PlugLoad1` declares a
  `0.91` multiplier, the applied multiplier closes the OCHRE `Other`
  bucket's residual from 4.89 percent to 0.05 percent over the 24-hour
  window.

- The envelope construction table's fail-open lookups are typed and
  auditable: a boundary whose construction, finish or insulation filter
  matches no row, whose candidate set is ambiguous, whose declared R is at or
  above the minimal-R sentinel, whose construction name is not in the table,
  or whose construction name does not resolve now reports a structured
  `envelope` warning in the run record instead of relaxing silently (the
  default `strict_envelope_lut = false`). Under `strict_envelope_lut = true`,
  an unmatched filter, ambiguity, an unknown or unresolved name, or a minimal-R
  clamp that would discard matched filters fails the build naming the HPXML
  boundary. The selected row's provenance (carrying each row's true 1-based
  physical `csv_line`, including on CRLF tables) reaches
  `ResolvedBoundary.lut`; fenestration bypasses the table entirely. Two fleet
  goldens re-captured: `fleet_mixed_offset`, whose `bldg0176227` home now
  degrades on the `envelope_lut.unmatched_filter` warning for its flat garage
  roof and so leaves the aggregate (the aggregate loses that home's unique
  columns, dropping from 45 to 34 columns, and its all-homes intersection
  widens 165 to 167 periods, while its per-home energy and peak power are
  bitwise unchanged), and `fleet_same_offset_300s`, whose three homes switch
  from the warning-carrying `bldg0176227` to the warning-free `bldg0000002`
  with the same three weather files and weights, so the single-offset fleet
  keeps a non-zero ok weight and still exercises multi-home aggregation. The
  other ten manifests are bitwise identical in the default and DST
  comparisons.

- Explicitly timestamped schedule CSVs (a `timestamp` or `time` column) now
  address their rows by the elapsed seconds from their first timestamp rather
  than from Jan 1, so a mid-year file reads its row 0 at the run's first
  step, and a table that cannot cover the run's span surfaces one
  schedule coverage warning (the checked span widens to the 24-hour
  warm-up day on sub-day runs with warm-up enabled). No golden manifest
  changes: every committed golden uses an index-only schedule with the
  annual calendar addressing.

- The engine's conditioned zone holds its setpoints: the ideal-capacity
  controller targets the band's bounds inclusively (the mid-band carry
  the heating bound with the delivery's bound-aware sign filter, the
  E+ ideal-load semantics), the synthetic fixtures' declared setpoint
  pairs reach the thermostat verbatim (the reconciliation's gap follows
  the unit's own declared band), the frozen interior horizontal film
  keys on the tilt's geometry (the roof-class ceiling enhanced
  4.040 W/(m²·K), the floor-class reduced 0.948), and the synthetic
  ground face carries no convective film. The BESTEST conditioned cases
  ran a two-step 20-to-13 C limit cycle (heating delivered every other
  hour) with loads 18-25 percent under the ASHRAE 140 band floors; they
  now hold their bounds and the loads close: 195 heating 3974.9
  (band [3951, 4217]) and cooling 601.9 ([592, 712]), 920 heating 3162.8
  ([2956, 3607]) and cooling 2678.6 ([2549, 3128]), 640 heating 2485.5
  ([2403, 2682]), 600 cooling 5469.3 ([5432, 6162]), 900FF peak 45.66
  ([43.3, 46.0]), 600FF min in band; the remainders (600 heating 0.8 %,
  395 heating 4.0 %, 900 heating 5.0 % under their floors; 600FF peak
  2.0 K over) pin on the drift baselines with their causes. The goldens
  re-captured: all eleven; none of them runs the ideal class, so their
  movement is the interior film's ceiling regime alone (the roof-class
  ceiling enhanced from the first rows), and the four fixtures that
  carry true floors were re-captured again with the floor geometry's
  outward tilt below. The HPXML `Floor` element's outward tilt follows
  its `FloorOrCeiling` (a floor faces down, 180 degrees, and takes the
  reduced film branch and the interior beam distribution; the attic
  ceiling faces up, 0), so the floors over garages, crawlspaces and
  neighbouring units no longer carry the ceiling's enhanced film; the
  resstock single-family parity fixture's zone MAE against OCHRE moves
  0.616 to 0.310 C.
  See `docs/PHYSICS_DECISIONS.md` ("The ideal controller targets the
  band's bounds inclusively", "The synthetic fixture's declared setpoint
  pair reaches the thermostat verbatim", "The frozen interior horizontal
  film keys on the tilt's geometry") and the D-031 direction-rule note.

- The ideal delivery's direction follows the target bound in every
  thermostat mode, not only the Deadband. A sticky Cooling mode inside
  its own hysteresis carries the mid-band heating-bound target; its
  solve is negative (the zone stays above the heating bound), and the
  old mode clamp delivered that capacity as cooling, driving the zone
  down the band to the heating setpoint. The band's freedom to float
  holds on the cooling side of the middle.

- The equipment configuration fields are stored in SI: the `Battery`, `PV`
  and `EV` constructors and the `BmsMode` / `ChargingStrategy` payloads
  take the SI names (`capacity_j`, `max_charge_w`, `capacity_w`,
  `max_charging_power_w`, `charger_capacity_va`, `inverter_capacity_va`,
  `surplus_deadband_w`, `min_charge_rate_w`, `max_export_w`,
  `fuel_economy_j_per_m`, `power_limit_w`, `v2l_max_discharge_w`,
  `v2g_max_discharge_w`), every renamed parameter keyword-only; the loads'
  raw keys carry the same rule (`active_power_w`, `phase_<n>_power_w`,
  `power_profile_max_w`, `power_constant_w`, `event_power_w_series`). The
  goldens re-captured: `full_year_hourly`, `full_year_900s_dst`,
  `leap_year_february_900s` (identical), `weather_wrap_900s` (identical),
  `month_boundary_billing_3600s` (identical), `consumer_shape_900s`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `resstock_2025_fleet`
  (identical), and the new `der_pv_battery_900s` and
  `der_pv_battery_ev_900s` captured first on the unfixed engine.
- The run state is SI (`net_electric_power_w` in the step dict, the
  telemetry getters `total_power_w` / `reactive_power_var` and the
  equipment `power_w` dict, the tariff's `step(net_power_w=...)` and its
  telemetry `cumulative_import_j` / `peak_demand_w`, the HELICS
  publications `total_power_w` / `reactive_power_var` /
  `equipment_{i}/power_w` / `pv_generation_w` with `units=W` / `units=VAR`,
  the gym's `total_power_w` observation and its ±100 000 W bounds, the
  reward context `total_power_w`, and the `size_pv_system` /
  `required_main_panel_ampacity` / `estimate_pv_capacity` surfaces taking
  and returning W keyword-only). The gas therms/hour columns and the
  billing's total import moved one therm-factor relative
  (1.3969e-7): HARES's therm and `btu_it_per_hour` are 100 000 ×
  `uom`'s rounded `btu_it` (105 505 600 J), 14.738 J per therm larger
  than OpenStudio-HPXML v1.12.0's, kept for bitwise neutrality; adopting
  the exact OpenStudio-HPXML constant is a numeric change of its own
  commit. Every other moved column moved in its last bits (the x1000/1000
  and J/kWh conversion pairs, ≤ 6.3e-15 scaled). The goldens re-captured:
  all eleven (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `fleet_mixed_offset`, `fleet_same_offset_300s`,
  `full_year_900s_dst`, `full_year_hourly`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`,
  `weather_wrap_900s`), captured twice byte-identical; the per-column
  movement recorded in `02-measurement.md` M-6.
- The control layer is SI: the actor parameters take the SI names
  (`capacity_j`, `max_charge_w`, `max_discharge_w`, `fuel_economy_j_per_m`,
  `average_speed_m_per_s`, `daily_drive_distance_mean_m`,
  `range_anxiety_distance_m`, `away_charge_power_w`,
  `surplus_deadband_w`), the `ControlSignal` fields and every Python
  signal surface take them (`power_setpoint(*, active_power_w, ...)`,
  `power_limit(*, max_power_w, ramp_rate_w_per_s=None)`,
  `reactive_setpoint(*, var)`, `ev_drive(*, energy_j)`,
  `ev_away_charge(*, power_w)`, keyword-only on `ControlSignal`,
  `DispatchRequest` and `Signal` alike), and the actor telemetry columns
  keep their kW reporting spellings over SI values. The goldens
  re-captured: all eleven, captured twice byte-identical; the per-column
  movement recorded in `02-measurement.md` M-6.

Every number a commit moves is recorded here: what moved, why, and the
golden fixtures re-captured.

- 2026-12-08: a same-zone (party or interior) boundary is one adiabatic
  zero-flux fin: the stack is cut at the EnergyPlus `Adiabatic` plane
  (`T_so = T_si`) where the kept capacitance equals the exact inside-face
  effective capacitance `sum_i C_i (R_before_i + R_i/2) / R_tot`, and
  each kept layer resolves by the ISO 13786 diurnal rule (three
  sub-layers per penetration depth). The former treatment kept
  `ceil(n/2)` layers and halved the cut layer's capacitance, and the
  envelope read-back carried a separate same-zone chain; the two are now
  one shared cut and rule, and `r_effective_m2k_w` is the physical
  kept-fin series resistance plus the interior film uniformly. A `<Door>`
  or `<Window>` attached to a same-zone adiabatic party wall is skipped
  before area subtraction (EnergyPlus `SurfaceGeometry.cc:5246`, `:5661`;
  OpenStudio-HPXML v1.12.0 `delete_adiabatic_subsurfaces()`; OCHRE
  `hpxml.py:109-133`), so the parent wall keeps its gross area. Every
  fixture carries a same-zone boundary, so all twelve goldens re-captured
  (`consumer_shape_900s`, `der_pv_battery_900s`,
  `der_pv_battery_ev_900s`, `economizer_shoulder_season`,
  `fleet_mixed_offset`, `fleet_same_offset_300s`, `full_year_hourly`,
  `full_year_900s_dst`, `leap_year_february_900s`,
  `month_boundary_billing_3600s`, `resstock_2025_fleet`,
  `weather_wrap_900s`), each captured twice byte-identical. The
  `Indoor Furniture` mass couples with its full adiabatic capacitance
  now (the `internal_mass_kwh` envelope load rises, for example 640.5 to
  776.1 kWh on `full_year_hourly`), the zone temperatures and the HVAC
  duty move with it, and the multifamily fixtures' party surfaces take
  the same zero-flux cut on top of the party-wall subsurface skip. The
  OCHRE 24 h parity records
  hold re-verified (the HVAC heating draw measures 32.7454 kWh against
  the recorded 32.4336 kWh, within the 2 percent record bound, so the
  records are unchanged). The 48 h OCHRE thermal trace's zone-temperature
  records moved past their 2 percent bound with the cut and are
  re-recorded in `tests/python/test_thermal_trace.py` (the worst 6 h
  divergence 1.7965 to 1.8920 C, the 48 h mean 0.3678 to 0.3815 C, the
  overnight worst 0.9723 to 0.7844 C, the overnight mean 0.3202 to
  0.3481 C). See `docs/PHYSICS_DECISIONS.md` ("A same-zone
  boundary is one adiabatic zero-flux fin") and D-033.

- 2026-12-07: multifamily party surfaces and party-wall doors resolve to
  their `Adjacent*` / `Door` constructions instead of the same-zone
  `Indoor Furniture` mass. The affected homes take the actual
  construction's interior-half thermal mass, including the CMU party-wall
  mass increase. Re-captured: `fleet_mixed_offset` and
  `resstock_2025_fleet`; the other ten goldens are bitwise identical in
  the default and DST comparisons.

- 2026-10-17: the heat pump's defrost penalty is applied by one model
  selected by the defrost config: with the discrete frost cycle (the
  default) `evaluate_defrost` feeds only the frost accumulator and the
  cycle's phases own the per-step multipliers (the Accumulating phase the
  bare frost derate without the duty factor, the Defrosting events the
  continuous average concentrated into the event window), and the cycle
  trigger honors its documented duty (`cycle_duration_s * (1 - tf)`
  frost-seconds, the EWMA persisting across events). The resistive
  defrost element's destination is one shared split (the configured zone
  fraction, default 0, the remainder frost-melt loss) across both paths.
  Re-captured: `fleet_mixed_offset`, `leap_year_february_900s`,
  `weather_wrap_900s`, `full_year_900s_dst`.

- 2026-10-17: a gas boiler's combustion residual (fuel input minus
  useful output) splits by the shared `combustion_loss_split` between
  the flue (outdoors, `flue_loss_fraction` default 0.9) and the jacket
  (the zone share); the residual was routed 100 percent to the zone as
  jacket loss. Re-captured: `fleet_mixed_offset`.

- 2026-10-08: the wet appliances' daily hot-water volume and annual energy
  follow the OpenStudio-HPXML v1.12.0
  `calc_clothes_washer_energy_gpd` / `calc_dishwasher_energy_gpd` cycles
  rule (operational in residents, Addendum 81 asset otherwise) instead of a
  fixed 15 L and 6 L per cycle replayed on the step; the volume is drawn
  through the `hot_water_clothes_washer` and `hot_water_dishwasher` schedule
  columns at the column's peak flow and is step-independent. Every golden
  re-captured: `full_year_hourly`, `full_year_900s_dst`, `leap_year_february_900s`,
  `weather_wrap_900s`, `month_boundary_billing_3600s`, `consumer_shape_900s`,
  `fleet_mixed_offset`, `resstock_2025_fleet` (each home has a washer or
  dishwasher and a water heater).

- 2026-10-14: the weather point values (dry bulb, dew point, relative
  humidity, pressure, wind speed and direction, sky cover, infrared,
  precipitation) follow EnergyPlus's Last Hour Interpolation at the
  step's end, replacing the PCHIP resampling and the half-hour record
  shift; the sky temperature is recomputed from the interpolated inputs,
  the ground temperature and surface albedo hold the hour's record, a
  sub-hourly file's records are read directly at its interval and an
  interval mismatch is a construction error; a step shorter than an hour
  must divide the hour. The new `first_hour_interpolation` config field
  (default `hour24`) picks the run's first hour's starting record;
  `ParsedWeather.record_label` replaces `midpoint_offset_secs`. Every
  golden re-captured (each fixture's weather reads move under the new
  rules); the per-golden deltas are in the measurement log.

- 2026-10-14: the solar irradiance values (GHI, DNI, DHI) follow
  EnergyPlus's midpoint interpolation for an hourly file at a step
  shorter than an hour: the hourly average is the value at the hour's
  midpoint, and the step's value is the linear interpolation between
  hour midpoints evaluated at the step's end, replacing the per-hour
  hold. GHI takes the same weights as beam and diffuse (EnergyPlus keeps
  no GHI; a recorded extension). Every golden re-captured again (the
  solar reads move); the per-golden deltas are in the measurement log,
  recorded separately from the point-value rule's.

- 2026-10-15: the warm-up converges by the EnergyPlus temperature and
  load criteria: after each repeated first day, every zone's daily
  maximum and minimum temperature and daily peak HVAC heating and
  cooling delivery are compared day over day against the tolerances
  (0.4 delta C and 0.04, EnergyPlus's defaults), with the minimum and
  maximum day counts (1 and 25). The old rule compared only the last
  step's conditioned-zone temperatures at 0.5 delta C and ignored
  loads, daily extremes, unconditioned zones and the day-count minimum.
  The `initialization_duration` settings are removed everywhere: the
  warm-up lives in `SimulationConfig.warmup` (the TOML `warmup =
  "disabled"` or a `[warmup]` table of the four criteria). The warmed
  fixtures' warm-ups run longer under the real criteria, so their
  initial conditions move and the goldens re-captured are
  `full_year_hourly`, `full_year_900s_dst`, `leap_year_february_900s`,
  `weather_wrap_900s`, `month_boundary_billing_3600s`,
  `fleet_mixed_offset` and `resstock_2025_fleet` (each warmed home's
  warm-up days changed); the warm-up-disabled fixtures
  (`consumer_shape_900s`, `fleet_same_offset_300s`) are unchanged. The
  days-run table and the first-day energy deltas are in the measurement
  log.

- 2026-10-15: Python dwellings warm up by default, as Rust ones do: the
  Python `SimulationConfig` gains the `warmup` keyword (an omitted
  keyword is the Rust default, `warmup=None` disables, a `WarmupConfig`
  sets the criteria) and the removed `initialization_duration` keyword
  is an error naming `SimulationConfig.warmup`. The calibration consumer
  never passed the keyword, so its evaluations warm up from this change;
  the consumer's fit absorbs it. No golden was re-captured: the golden
  manifests run through the Rust adapter, which this change does not
  touch.

- 2026-10-15: the billing month boundary: a step's energy bills to the
  billing period whose span holds it (the dwelling passes the tariff
  evaluator the step's end time, so the period closes on the fold of the
  step its boundary ends), and the monthly cycle's period ends keep the
  first period's start day of month as their anchor, clamped to each
  month's length, so a clamped boundary (a February end among them) no
  longer drifts the chain. The boundary step's energy, cost and peak
  move from the closing period's summary to the opening one's in every
  tariffed run that spans a cycle boundary; the totals across the
  periods are unchanged, every kWh billed exactly once. A tariff
  attached exactly at a boundary and a from-start run now book the
  boundary step to the same period. The Python billing summaries move
  the same way. No golden was re-captured: the one tariffed golden
  closes no billing boundary inside its run, and all nine are bitwise
  (compare-all 8 + dst 1).

- 2026-10-16: the end-use rollup classifies equipment by its typed
  end use (the descriptor's declared end use through the catalogue),
  never by its name string; the name classifiers
  (`equipment_name_to_end_use`, `is_hvac_or_wh`, `is_ev`, `has_soc`,
  `is_heat_pump_heater`, `is_cooling_equipment`, `is_pv`,
  `is_compressor_equipment`, `display_name_to_end_use_key`) are
  deleted. Every golden re-captured: in the resstock homes the
  `TV` plug load's power moves from the `other` end use to
  `plug_loads` (the class declares `plug_loads`; the name string fell
  to `other`), and in every fixture the `Cooking Range`'s power moves
  from `cooking` to `other` (the range is an event-based load whose
  descriptor declares `other`; the name string claimed `cooking`), so
  the `cooking` end-use aggregate column disappears from every golden
  schema and the per-end-use peaks and energies re-bucket. The parity
  homes' per-equipment columns are otherwise unchanged (their
  classes' declared end uses agree with the old name mapping), and the
  per-end-use totals across the aggregates are unchanged: the rollup
  re-buckets, it does not move energy between equipment. The all-classes
  catalogue pins (`tests/fixtures/schema/`) re-captured with the same
  cause (the phantom EV columns of the event-based load and the
  television pin are gone; the pool and spa heaters leave the HVAC
  family; the ideal load, the `HPWH` alias and the indirect tank gain
  the HVAC family their declarations carry; the ground-source and
  water-loop heat pump heaters gain the defrost and ER columns their
  pan heater declaration carries and the old name matcher missed).
- 2026-10-16: a not-applicable output value is null, never 0.0: every
  output column's cell where the underlying quantity does not apply to
  the current state reads null (the Arrow null, Python `None` in the
  polars frames), so means and sums are not poisoned by zeros-as-data.
  The catalogue declares every variable's nullability; the not-nullable
  quantities (the electric power, gas power, energy, capacity, reactive
  power, ER power, fan power, main power, runtime fraction, latent
  gains, schedule state and end-use aggregates: physically zero when
  inactive) keep their zeros. The heat pump's and air conditioner's COP
  is null when the step's compressor did not run, the sensible heat
  ratio null when the step delivered no sensible cooling, an actor
  telemetry key the actor did not emit is null, the setpoint columns
  are null before the first reconcile, and a column no producer claims
  (the unmet-load column) is null. Every golden re-captured (compare-all
  8 + dst 1, twice byte-identical): the unmet column's cells 0.0 to
  null and the schema's nullable flags; no metric, health or billing
  figure moved.

- 2026-10-16: the fleet's `Enum` columns (the per-equipment operating
  modes and compressor speed, the EV connection state and charging
  level, an actor's declared enum channel) fold by the weighted Mode in
  both fleet stages, replacing the mean of mode codes the unit-keyed
  rules took: each home's period reduction takes the most frequent code
  (ties to the lowest code, the reporting reducer's own Mode rule, fed
  the enum's label count from the schema field's new `enum_labels`
  metadata) and the across-homes fold takes the code with the greatest
  summed home weight. A mean over mode codes is no code and is never
  taken; binary state columns keep the weighted mean (the duty
  fraction). No golden re-captured: the fleet goldens' verbosity-2
  selection holds no `Enum` column, and every golden compares bitwise
  (compare-all 8 identical, the dst set identical).

- 2026-10-16: the run metrics are independent of the reports' verbosity
  and selection: when a run requests metrics, the metrics' inputs
  resolve from the producer surface (the row plan's full declared
  surface, every catalogue variable the dwelling's producers can
  produce) instead of the union of the reports' selected columns, so
  `RunResult.metrics` is identical at every verbosity and with no
  report at all. Before, the envelope-component metrics computed only
  where the selection carried the verbosity-4 delivered columns and the
  verbosity-6 gain columns (`envelope_loads_kwh` None and the HVAC COPs
  None below verbosity 4, the per-end-use maps empty at verbosity 0);
  after, the same components compute at every verbosity, and the
  verbosity-8 values are bitwise unchanged. Every golden re-captured:
  in each the `envelope_loads_kwh` and the two HVAC COP fields move
  from null to their verbosity-8 values and no frame product, schema or
  other metrics field moves; the per-golden values are in the
  measurement log. A run that does not request metrics is unchanged
  (`None`, nothing computed).

- 2026-10-16: the ResStock fleet's start is declared, not hardcoded: every
  home starts Jan 1 00:00 local standard time at its own site's standard
  offset (the site-location resolution the built dwelling runs) in the
  weather file's own year for an actual-year release (2025.1, AMY: the
  calendar year whose hours the file's records cover, read from the
  file's dated stamps, so an AMY 2018 file runs 2018, not the last
  stamp's 2019), and the caller's `typical_year` argument for a
  typical-year release (2024.x, TMY3: no built-in year). The release
  declares the weather-year rule (`weather_year` = `actual` for 2025.1,
  `typical` for 2024.x), and a building whose weather file cannot be
  resolved or read is a construction error naming every failing building
  with its county (the warned empty weather path is gone). `Fleet.from_resstock`
  gains the `typical_year=None` keyword. `resstock_2025_fleet`
  re-captured: the movement is the `Time` labels' year (2019 to 2018)
  in the `aggregate` and `covered_weight` products only - every energy,
  power and weather column is bitwise unchanged (the homes read the
  same records of the file: the same month, day and hour), and the
  `homes` and `fleet_report` products are bitwise unchanged.

- 2026-10-16: a missing defaults directory is an error and Python uses the
  packaged defaults. The defaults source's base directory is required
  everywhere (no caller falls back to a working-directory `defaults`, so
  the numbers a run produces no longer depend on where it was started),
  and every sub-table the loader reads is a required file: the HVAC
  multispeed CSV, the water-heating CSV, the EV vehicle mapping, the
  generator efficiency curve and the envelope LUT's three CSVs - a
  missing, unreadable or malformed one fails the load naming the file,
  the envelope LUT's failure no longer warns into the lumped fallback-R
  path, and the `HARES_STRICT_DEFAULTS` environment variable is gone
  (the loader has one behaviour, the strict one). In Python,
  `defaults=None` (the default) reads the packaged defaults tree the
  installed package carries, resolved from the package's own location
  (`hares.defaults_dir()`); an explicit path overrides it. The wheel
  carries the tree at `hares/defaults/` with no top-level `defaults/`
  entry (it moved from the repository root into `python/hares/defaults/`,
  so `maturin develop` resolves the same packaged path). Every golden
  re-captured: the products are bitwise identical, the recorded
  movement is the manifests' `defaults_dir` provenance string
  (`defaults` to `python/hares/defaults`) and the capture head; the
  defaults digest is unchanged (the digest runs over tree-relative
  paths and bytes).

- 2026-10-16: the fleet's `Time` labels are the local site time: the
  fleet's `aggregate` and `covered_weight` products carry a naive
  `Timestamp(Millisecond, None)` at each period's start, the convention
  every per-dwelling output follows, replacing the Utf8 RFC 3339
  strings (an undeclared fleet and `Instant(+00:00)` rendered each
  row's start instant in UTC with a `Z` suffix, `Instant(offset)` at
  the declared offset, `LocalClock` as bare text). A single-offset
  fleet's labels are the homes' own local wall clock; a multi-offset
  fleet declares its alignment and `LocalClock` labels by the local
  wall clock each folded home's step starts at, `Instant(offset)` by
  the declared reference zone's. The schema metadata records the offset
  or the reference zone as `hares:utc_offset_s` (under `LocalClock` no
  single offset applies and none is recorded). The three fleet goldens
  re-captured (`fleet_mixed_offset`, `fleet_same_offset_300s`,
  `resstock_2025_fleet`): the movement is the `Time` labels only in the
  `aggregate` and `covered_weight` products; every energy, power and
  weather column and the `homes` and `fleet_report` products are
  bitwise unchanged. The other goldens are bitwise identical
  (compare-all 8 + dst 1).

- 2026-10-17: the fleet's variables fold by their declared kind, not by
  unit string: each home's period reduction takes the variable's
  declared over-time rule (a quantity declared `Sum` sums its steps
  instead of averaging them, a running total takes its value at the
  period's last valid step) and the across-homes fold takes the kind's
  rule (energy and power the weighted sum, temperature, ratio and state
  the weighted mean, a quantity its declared across-homes rule, an enum
  the weighted Mode), replacing the unit-keyed tables and their
  fallbacks. A fleet's ratio, binary state, mode code and
  intensive-quantity cells are no longer weighted sums over homes, and
  a per-step count or volume is no longer averaged over the period. The
  declared rules reach the fold as schema field metadata: the schema
  builders write every variable's `kind`, over-time `aggregation` and,
  for a quantity, `across_homes` tag beside the unit. The `enum` unit
  symbol merges into `code` (no catalogue variable declared it, so no
  column's unit metadata changes). No golden re-captured: the fleet
  goldens' verbosity-2 selection holds only energy, power and
  temperature columns, whose unit-keyed rules already matched the
  declared ones, and every golden compares bitwise (compare-all 8
  identical, the dst set identical). A fleet run at a selection holding
  the columns the fallback got wrong moves those cells: the acceptance
  run's delta (three weather channels, from the weighted sum to the
  weighted mean) is in the measurement log.
- 2026-10-17: a dwelling with no schedule file runs the HPXML thermostat's
  own hourly weekday and weekend profiles, or the manual-thermostat default
  profile when the HPXML declares no thermostat, instead of the generated
  schedule's constant setpoint columns (the profile's first weekday hour,
  or 20 C heating and 24 C cooling when the HPXML has none): the generated
  schedule carries no setpoint column, so each side resolves by the
  setpoint-source rule and the resolution's active source is recorded and
  logged at debug level. No golden fixture moves: no golden manifest runs a
  generated schedule, compare-all 8 and the dst set's 1 are bitwise
  identical compared twice on the final state, and the acceptance run's
  every variable is bitwise identical before and after on this line (the
  constant columns' removal landed with the phase-1 fold, before any row's
  capture; the acceptance tests fail against the reverted generator, which
  still wrote the constants). No golden re-captured.

- 2026-10-17: a schedule file's `heating_setpoint` and `cooling_setpoint`
  columns are read in degrees Fahrenheit, OpenStudio-HPXML's
  detailed-schedule convention, and converted to Celsius at the parse with
  the uom conversion, once per value (they were read as Celsius, so a
  schedule written for the HPXML ecosystem drove the thermostat at, for
  example, 70 C). The input schema's column table states the unit as
  Fahrenheit. No golden moves: no golden manifest's schedule carries a
  setpoint column (the census), and compare-all 8 and the dst set's 1 are
  bitwise identical compared twice on the final state. No golden
  re-captured.

- 2026-10-17: the Fahrenheit-to-Celsius conversion
  (`hares_physics::units::temperature_f_to_c`) follows the faithful
  formula `(t - 32.0) * 5.0 / 9.0` instead of the `uom` conversion: uom
  reaches Celsius through the kelvin base with rounded offset constants
  (`(t + 459.67) * 5/9 - 273.15`), which landed the result ulps off the
  formula's exact value (70 F converted to 21.1111111111112 instead of
  21.111111111111114, 25 ulps high; found by the Fahrenheit setpoint
  test's independent bit pin, which the schedule-setpoint row's review
  required). The water mains temperature moves at the same scale in
  every run, so the run numbers shift in their last few digits: all
  nine goldens re-captured (`consumer_shape_900s`, `fleet_mixed_offset`,
  `fleet_same_offset_300s`, `full_year_hourly`,
  `leap_year_february_900s`, `month_boundary_billing_3600s`,
  `resstock_2025_fleet`, `weather_wrap_900s`, `full_year_900s_dst`;
  compare-all 8 and the dst set's 1 bitwise identical after; the
  movement is the metrics' last few digits, for example the consumer
  shape's heating COP 39.192071398252686 to 39.192071398252665 and its
  cooling COP 2.8742769469758733 to 2.874276946975894). The
  water-heater autosizing's mains bound moves from the exclusive
  (0, 50) C to [0, 50) C with it: the Burch-Christensen clamp floor
  (32 F) converts to exactly 0 C under the faithful formula, while the
  previous conversion's rounding sat an epsilon above the floor and
  never met the exclusive bound; 0 C is the weather's own value, not a
  stand-in, and negatives stay rejected.

- 2026-10-17: a constant setpoint override (`setpoint.heating_setpoint_c`
  or `setpoint.cooling_setpoint_c` in an equipment's override) replaces
  the schedule column, the HPXML setpoints and the default profile the
  resolution stamped for that side, instead of being accepted and never
  applied: the merge removes the matching `*_setpoint_source` when the
  override sets the constant, and the resolved read-back records the
  constant as the side's active source. The deadband reconciliation at
  equipment init never moves a side the config names a constant for, and
  a violation with both sides named is a construction error (named
  constants never move; only the unnamed axis opens the gap). No
  golden re-captured: no golden sets a setpoint override and every golden
  compares bitwise (compare-all 8 identical, the dst set identical); the
  override's own delta is in the measurement log.

- 2026-10-17: the infiltration set-up's three defaults follow the
  OpenStudio-HPXML v1.12.0 rules instead of HARES's own: a missing
  `InfiltrationHeight` takes the estimate ported from
  `defaults.rb:5789-5856` (`get_infiltration_height_and_volume`), a
  missing `HasFlueOrChimneyInConditionedSpace` the rule over the resolved
  heating systems and water heaters (`defaults.rb:5096-5132`, the AFUE
  and energy-factor thresholds 0.89 and 0.63), a missing
  `ShieldingofHome` the facility type's default (`defaults.rb:822-830`),
  and a building with neither `ShieldingofHome` nor
  `ResidentialFacilityType` is an error naming the facility type. The
  read-back's infiltration record carries the evaluated height, flue flag
  and shielding class beside the measurement. No golden re-captured:
  every golden's HPXML declares all three elements and every golden
  compares bitwise (compare-all 8 identical, the dst set identical); the
  delta on the fixtures that lack them is in the measurement log.
- 2026-10-18: the PV roof attachment and coverage are read from the typed
  `PvConfig` (capacity, tilt, azimuth and the attachment decided at
  assembly against the envelope's registered roof orientation), replacing
  the untyped bag-key plumbing; a roof whose summed PV coverage exceeds
  its area is an assembly error where the coverage was silently clamped,
  and a PV that matches no roof warns with the nearest roof's
  differences. No golden fixture moves: the typed values are bitwise
  those the bag carried, the matching picks the same roofs on every
  fixture, no fixture over-subscribes, and the collector-area constant's
  per-watt rounding is absorbed by the coverage division (compare-all 10
  bitwise, the dst set's 1 included). No golden re-captured.
- 2026-10-18: the OpenStudio-HPXML unavailable periods apply to the end
  uses their table rows name: the four period types become per-step
  flags on the run's calendar schedule rows, the schedule columns their
  rows apply to zero on the flagged steps (file and generated schedule
  alike, the profile-driven loads gated by the class's declared row),
  the design levels come from the pre-period column, the schedule
  files' own four flag columns must match the periods, the HVAC's duty
  forces to 0 with the setpoints unchanged, the water heater's control
  setpoint holds 2 C (freeze protection, standby losses continue), a
  battery or an EV idles, and the natural-ventilation availability
  rides every period. No golden fixture moves: the only golden home
  whose window carries a period (consumer_shape_900s, the 2018-10-04
  No Space Heating day) does not call for heat on those steps (the
  differential run over the window delivers zero heating with and
  without the period), so compare-all 10 + dst 1 are bitwise identical.
  No golden re-captured.
