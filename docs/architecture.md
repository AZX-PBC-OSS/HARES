# HARES Architecture

HARES (High-performance Agent-based Residential Energy Simulation) is a high-fidelity residential building energy simulator written in Rust with Python bindings. It models thermal dynamics, HVAC equipment, distributed energy resources, and occupant schedules at sub-minute resolution.

## Workspace & Crate Dependency Graph

HARES is organized as a Rust workspace with 10 crates arranged in a strict DAG:

```mermaid
graph TD
    types[hares-types]
    physics[hares-physics]
    control[hares-control]
    envelope[hares-envelope]
    equipment[hares-equipment]
    input[hares-input]
    output[hares-output]
    tariff[hares-tariff]
    core[hares-core]
    fleet[hares-fleet]
    python[hares-python]

    physics --> types
    control --> types
    envelope --> types
    envelope --> physics
    equipment --> types
    equipment --> physics
    equipment --> control
    input --> types
    input --> physics
    input --> envelope
    input --> equipment
    output --> input
    output --> types
    output --> physics
    output --> equipment
    tariff --> types
    core --> types
    core --> physics
    core --> control
    core --> envelope
    core --> equipment
    core --> input
    core --> output
    core --> tariff
    fleet --> core
    fleet --> input
    fleet --> output
    fleet --> types
    python --> core
    python --> fleet
    python --> control
    python --> equipment
    python --> types
    python --> input
    python --> output
    python --> tariff

    style types fill:#e8f4fd,stroke:#2196F3
    style physics fill:#e8f4fd,stroke:#2196F3
    style control fill:#e8f4fd,stroke:#2196F3
    style envelope fill:#fff3e0,stroke:#FF9800
    style equipment fill:#e8f5e9,stroke:#4CAF50
    style input fill:#fce4ec,stroke:#E91E63
    style output fill:#fce4ec,stroke:#E91E63
    style core fill:#f3e5f5,stroke:#9C27B0
    style fleet fill:#f3e5f5,stroke:#9C27B0
    style python fill:#fff9c4,stroke:#FFC107
```

| Crate | Role |
|-------|------|
| **hares-types** | Leaf dependency. Shared types: `EnvironmentState`, `PortContribution`, `PortSlots`, `ControlSignal`, `DomainSolver` trait, error types |
| **hares-physics** | Pure physics: psychrometrics, coupled dynamic duct model and ASHRAE 152 DSE, solar position, Perez irradiance, infiltration (ASHRAE 152), film coefficients, mains water temperature |
| **hares-control** | Control signal definitions, capability bitflags, dispatch routing |
| **hares-envelope** | RC thermal network, state-space discretization, thermal/humidity/electrical/fluid domain solvers |
| **hares-equipment** | `Equipment` trait + implementations: HVAC, battery, PV, water heater, EV, generators, scheduled/event loads |
| **hares-input** | Input parsers: HPXML building geometry, EPW/TMY3/PSM3 weather, CSV schedules, ResStock metadata, defaults/LUT, the simulation config |
| **hares-output** | Output writing: the streaming Arrow/Parquet/CSV recorder, the variable catalogue, metrics, period reducers |
| **hares-tariff** | Electric and gas tariffs: URDB parsing, time-of-use evaluation, demand charges, billing summaries |
| **hares-core** | Dwelling orchestrator, simulation engine, environment manager, clock, checkpointing |
| **hares-fleet** | Parallel multi-dwelling simulation via Rayon, aggregation, progress tracking |
| **hares-python** | PyO3 bindings: `PyDwelling`, `PyFleet`, DataFrame conversion, RL gym interface |

---

## Core Architectural Pattern: Environment / Config / Port Decoupling

The central design principle is **strict separation** between environment observation, equipment behavior, and inter-component communication. No component directly references another; all interaction flows through three typed interfaces:

```mermaid
graph LR
    subgraph "Read-Only Observation"
        ENV["EnvironmentState<br/>(zones, weather, grid, time)"]
    end

    subgraph "Equipment Models"
        EQ1["PV"]
        EQ2["Battery"]
        EQ3["Heat Pump"]
        EQ4["Water Heater"]
    end

    subgraph "Write-Only Output"
        PORTS["PortSlots<br/>(thermal, electrical, fuel, fluid)"]
    end

    subgraph "Domain Solvers"
        TS["ThermalSolver"]
        ES["ElectricalSolver"]
        HS["HumiditySolver"]
        FS["FluidSolver"]
    end

    ENV -->|"&EnvironmentState"| EQ1
    ENV -->|"&EnvironmentState"| EQ2
    ENV -->|"&EnvironmentState"| EQ3
    ENV -->|"&EnvironmentState"| EQ4

    EQ1 -->|"accumulate()"| PORTS
    EQ2 -->|"accumulate()"| PORTS
    EQ3 -->|"accumulate()"| PORTS
    EQ4 -->|"accumulate()"| PORTS

    PORTS -->|"read contributions"| TS
    PORTS -->|"read contributions"| ES
    PORTS -->|"read contributions"| HS
    PORTS -->|"read contributions"| FS

    TS -->|"DomainUpdate"| ENV
    ES -->|"DomainUpdate"| ENV
    HS -->|"DomainUpdate"| ENV
    FS -->|"DomainUpdate"| ENV
```

### EnvironmentState (Immutable Input)

Every equipment model and solver receives the same read-only snapshot each timestep:

```rust
pub struct EnvironmentState {
    pub zones: Vec<ZoneState>,              // indoor temp, humidity, volume per zone
    pub weather: WeatherState,              // outdoor conditions, solar irradiance per surface
    pub grid: GridState,                    // utility voltage, frequency, island bus voltage
                                            // (outage/islanding: see outage-behavior.md)
    pub custom_domains: Vec<DomainUpdate>,  // solver outputs from previous step
    pub schedule_row: Option<usize>,        // schedule row this step addresses
    pub current_time: DateTime<FixedOffset>,
    pub time_res: Duration,
}
```

Equipment never knows about file formats (HPXML, EPW). The `EnvironmentManager` in `hares-core` is the sole producer, consuming parsed weather/schedule data and computing derived fields (wet-bulb, mains water temp, solar position).

Full weather pipeline details — EPW parsing, sub-hourly resampling, solar position, Perez tilted irradiance, psychrometrics, and mains water temperature:

| Topic | Document |
|-------|----------|
| Weather ingestion, derived quantities, per-timestep state construction | [Weather Pipeline](weather-pipeline.md) |
| Schedule source variants, time-window lookups, boundary policies | [Schedule Sources](schedule-sources.md) |

### PortSlots (Typed Accumulator Bus)

Equipment writes contributions via a push model. Solvers read accumulated totals.

```rust
pub enum PortContribution {
    Thermal  { zone, sensible_gain_w, latent_gain_w, category },
    Electrical { active_power_w, reactive_power_var },
    Fuel     { fuel_type, consumption_w },
    Fluid    { loop_id, flow_rate_kg_s, supply_temp_c, return_temp_c, fluid_type },
    Custom   { domain_id, payload: [f64; 16] },
}
```

`PortSlots` pre-allocates accumulators at init from equipment port declarations. Per-zone thermal accumulators track category breakdowns (HVAC heating, HVAC cooling, internal gains, jacket loss, duct loss, HVAC dehumidification, residual ideal HVAC) in fixed-size `[f64; THERMAL_CATEGORY_COUNT]` arrays to avoid hot-path allocation.

### ControlSignal (Capability-Gated Dispatch)

External controllers (Python, RL agents) push `DispatchRequest` objects into a queue. Each request targets equipment by name or end-use and carries a typed signal:

```rust
pub enum ControlSignal {
    ThermalSetpoint   { heating_setpoint_c: Option<f64>, cooling_setpoint_c: Option<f64>, deadband_c: Option<f64> },
    HumiditySetpoint  { target_rh: f64, min_rh: Option<f64>, max_rh: Option<f64> },
    PowerSetpoint     { active_power_w: f64, reactive_power_var: Option<f64>, min_soc: Option<f64>, max_soc: Option<f64> },
    PowerLimit        { max_power_w: f64, ramp_rate_w_per_s: Option<f64> },
    SOCTarget         { target_soc: f64, min_soc: Option<f64>, max_soc: Option<f64> },
    ModeOverride      { mode: OperatingMode },
    DutyCycle         { on_fraction: f64, period_s: Option<f64> },
    LoadFraction      { fraction: f64 },
    CurtailmentPercent { percent: f64 },
    ReactiveSetpoint  { var: f64 },
    PowerFactorSetpoint { power_factor: f64 },
    InverterPriorityMode { priority: InverterPriority },
    ProtocolNative    { protocol: ProtocolId, payload: Vec<u8> },
    GridConnect        { connected: bool },
    SelfConsumption    { enabled: bool, solar_only_charging: bool },
    DemandResponse     { level: DRLevel, duration_s: Option<f64> },
}
```

Equipment declares `ControlCapabilities` bitflags. The `apply_control()` method validates capabilities, central numeric bounds, and remote DR addressability in that order before dispatching to `apply_signal()`.

---

## Equipment System

### Equipment Trait

All equipment implements a single object-safe trait enabling heterogeneous `Vec<Box<dyn Equipment>>`:

```mermaid
classDiagram
    class Equipment {
        <<trait, Send + Sync>>
        +descriptor() &EquipmentDescriptor
        +ports() &[PortDeclaration]
        +init(config, env) Result
        +prepare_control(env)
        +update_control(env) OperatingMode
        +step(env, dt, ports) Result
        +telemetry() &Telemetry
        +save_state() Vec~u8~
        +load_state(state) Result
        +apply_control(signal) Result
        +apply_control_unchecked(signal) Result
        +validate_signal(signal) Result
        +apply_signal(signal) Result
        +hvac_controller() Option~ResolvedHvacController~
        +prepare_hvac_controller_update(update) Result
        +apply_hvac_controller(update) Result
    }

    class EquipmentDescriptor {
        +id: EquipmentId
        +name: String
        +end_use: EndUse
        +equipment_type: Cow~str~
        +stage: ExecutionStage
        +fuel: FuelType
        +zone: Option~ZoneId~
        +control_capabilities: ControlCapabilities
        +telemetry_fields: Vec~TelemetryField~
    }

    class HeatPump {
        -biquad_cap_coeffs
        -biquad_eir_coeffs
        -defrost_model
        -speed_control
    }

    class Battery {
        -ocv_model
        -degradation_state
        -soc, voltage, current
        -thermal_model
    }

    class PV {
        -sam_lut / pvwatts_model
        -soiling_model
        -inverter_priority
        -arrays: Vec~PvArray~
    }

    class WaterHeater {
        -stratified_tank_model
        -element_control
        -draw_profile
    }

    Equipment <|.. HeatPump
    Equipment <|.. Battery
    Equipment <|.. PV
    Equipment <|.. WaterHeater
    Equipment --> EquipmentDescriptor
```

### Execution Stages

Equipment is sorted into stages that enforce causal ordering:

| Stage | Equipment | Rationale |
|-------|-----------|-----------|
| `Independent` | PV, scheduled loads, event loads | No dependency on other equipment output |
| `Electrical` | Battery, EV, generator | Depends on net electrical state from independent equipment |
| `Thermal` | HVAC, water heater, dehumidifier | Depends on zone temperatures and electrical state |

### Equipment Registry

A factory pattern maps OCHRE class strings to constructor functions:

```rust
type EquipmentFactory = Box<dyn Fn(EquipmentConfig) -> Box<dyn Equipment> + Send + Sync + 'static>;

pub struct EquipmentRegistry {
    factories: HashMap<String, EquipmentFactory>,
}
```

Equipment is instantiated dynamically from HPXML-derived `EquipmentSpec` entries during dwelling construction.

### Equipment Type Documentation

Detailed per-equipment documentation covering internal physics models, port interactions, control signal handling, and telemetry:

| Equipment | Document |
|-----------|----------|
| Heat Pump, Furnace, Boiler, AC, Thermostat, Dehumidifier, Baseboard | [HVAC Equipment](equipment/hvac.md) |
| Battery (OCV, degradation, thermal) | [Battery](equipment/battery.md) |
| PV (SAM-NOCT, soiling, inverter control) | [PV](equipment/pv.md) |
| Water Heater (resistance, gas, HPWH, tankless) | [Water Heater](equipment/water-heater.md) |
| EV Charger (archetypes, V2L, charging curves) | [EV Charger](equipment/ev.md) |
| Generator / Fuel Cell (CHP, ramp control) | [Generator](equipment/generator.md) |
| Scheduled Load, Event-Driven Load, Portable Heater | [Loads](equipment/loads.md) |
| Control System, OpenADR/DR, OCHRE compat | [Control System](equipment/control-system.md) |
| Envelope: HPXML -> RC network -> state-space | [Envelope Construction](equipment/envelope-construction.md) |

---

## Simulation Loop

Each timestep follows a strict multi-phase pipeline:

```mermaid
sequenceDiagram
    participant Clock as SimClock
    participant Env as EnvironmentManager
    participant Ctrl as ControlDispatcher
    participant EqI as Equipment (Independent)
    participant EqE as Equipment (Electrical)
    participant EqT as Equipment (Thermal)
    participant Ports as PortSlots
    participant Solvers as Domain Solvers
    participant Rec as StreamingRecorder

    Clock->>Env: current_time, zone_states
    activate Env
    Env-->>Env: fetch weather, schedule, solar position
    Env->>EqI: EnvironmentState (immutable)
    deactivate Env

    Note over EqT: Step 1c: Thermal Control Preparation
    loop each Thermal equipment
        EqT->>EqT: prepare_control(env)
    end

    Ctrl->>EqI: dispatch queued ControlSignals
    Ctrl->>EqE: dispatch queued ControlSignals
    Ctrl->>EqT: dispatch queued ControlSignals

    Note over EqT: Step 2a: Thermal Control Commit
    loop each Thermal equipment
        EqT->>EqT: update_control(env)
    end

    Note over Ports: Phase 2b: Occupancy Gains
    Ports->>Ports: accumulate occupant sensible + latent heat

    Note over EqI,Ports: Phase 3a: Non-Thermal Equipment
    loop each Independent + Electrical equipment
        EqI->>EqI: update_control(env)
        EqI->>Ports: step(env, dt, ports) → accumulate contributions
    end

    Note over EqT,Ports: Phase 3b: Thermal Equipment
    loop each Thermal equipment
        EqT->>Ports: step(env, dt, ports) → accumulate contributions
    end

    Note over Solvers: Phase 4: Envelope Resolution
    Ports->>Solvers: read accumulated contributions
    Solvers->>Solvers: ThermalSolver: RC state-space integration
    Solvers->>Solvers: HumiditySolver: latent balance
    Solvers->>Solvers: ElectricalSolver: power aggregation
    Solvers->>Solvers: FluidSolver: loop enthalpy
    Solvers->>Env: DomainUpdate → custom_domains

    Note over Env: Phase 4b: Zone State Update
    Env->>Env: apply_thermal_update_to_zones()
    Env->>Env: apply_humidity_update_to_zones()

    Rec->>Rec: record step (Arrow batch)
    Ports->>Ports: zero() all accumulators
    Clock->>Clock: advance step
```

### Phase Detail

1. **Environment Update** -- `EnvironmentManager` addresses weather by local calendar date and schedule cyclically for the current step, computes solar position via Perez model, derives psychrometric state, produces fresh `EnvironmentState`
2. **Control Dispatch** -- Dequeues `DispatchRequest` items, routes by name or end-use, calls `apply_control()` with capability gating
3. **Occupancy Gains** -- Accumulates occupant-driven sensible and latent heat into `PortSlots` thermal accumulators before equipment runs
4. **Equipment Execution** -- Stage-ordered: Independent, then Electrical, then Thermal. Thermal equipment runs `prepare_control()` in Step 1c before actor dispatch and solver feedback, then `update_control()` in Step 2a after dispatch, leaving only `step()` in Phase 3b; HVAC implementations override `prepare_control()` to be non-committing (and new HVAC families must do the same), while non-HVAC and custom thermal equipment inherit the committing default that delegates to `update_control()`. Each equipment's `step()` writes contributions to `PortSlots`
5. **Envelope Resolution** -- Domain solvers read port accumulations, solve physics, return `DomainUpdate` with new zone temperatures, humidity, power state. Zone states are then updated via `apply_thermal_update_to_zones()` and `apply_humidity_update_to_zones()` as separate operations
6. **Output Recording** -- `StreamingRecorder` buffers rows into Arrow `RecordBatch`, flushes to Parquet/CSV at configurable chunk sizes

### Invariants & Observability

Conservation-law invariant checks, the zero-cost observer system for deep step-level debugging, and diagnostic CSV output are documented separately:

| Topic | Document |
|-------|----------|
| Invariant checks, observer system, diagnostic output, debugging workflows | [Invariants & Observability](invariants-and-observability.md) |

---

## Building Information Model (BIM)

### HPXML Parsing Pipeline

```mermaid
graph TD
    HPXML["HPXML File"] --> Parser["hares-input::hpxml::parse()"]
    Parser --> Building["Building struct"]
    Building --> Zones["Vec&lt;Zone&gt;<br/>Conditioned, Attic, Garage, Foundation"]
    Building --> Boundaries["Vec&lt;Boundary&gt;<br/>Wall, Roof, Floor, Door, Slab, RimJoist"]
    Building --> Windows["Vec&lt;Window&gt;<br/>SHGC, U-factor, shading, area"]
    Building --> Site["Site<br/>lat, lon, elevation, type"]
    Building --> EquipSpec["Vec&lt;EquipmentSpec&gt;<br/>HVAC, DHW, PV, Battery, etc."]

    Zones --> Conv["dwelling/conversions.rs"]
    Boundaries --> Conv
    Windows --> Conv
    Conv --> ZoneInputs["ZoneInput<br/>volume, floor area, infiltration"]
    Conv --> BoundaryInputs["BoundaryInput<br/>material layers, orientation, tilt"]
    ZoneInputs --> RCBuild["boundary_rc::build()"]
    BoundaryInputs --> RCBuild
    RCBuild --> RCNet["RCNetwork<br/>nodes, resistances, capacitances"]
    RCNet --> SS["StateSpaceModel<br/>A_d, B_d, C, D"]
```

### Zone Model

Zones are thermal volumes identified by `ZoneId(u16)`:
- **Primary zone** (`ZoneId(1)`): conditioned living space
- **Secondary zones**: attics, basements, garages, crawlspaces
- **Outdoor** (`ZoneId(0)`): boundary condition

Each zone carries temperature, humidity ratio, relative humidity, wet-bulb temperature, and volume.

### Boundary & Surface Representation

Each boundary is a 1D heat-conduction chain with material layers:

```
Exterior Film → [Material Layer 1] → [Material Layer 2] → ... → Interior Film → Zone Air
  R_ext            R₁, C₁              R₂, C₂                    R_int
```

Material layers store conductivity (W/m-K), density (kg/m³), specific heat (J/kg-K), and thickness (m). Exterior surfaces carry solar absorptance, longwave emissivity, tilt, and azimuth for solar/LWR calculations.

---

## Thermal State Solver

The envelope is modeled as a lumped-parameter RC (resistance-capacitance) network discretized into a linear time-invariant (LTI) state-space system.

### RC Network Construction

```mermaid
graph LR
    subgraph "Exterior"
        OA["Outdoor Air<br/>T_outdoor"]
        GND["Ground<br/>T_ground"]
    end

    subgraph "Envelope RC Network"
        EF["Exterior Film<br/>R_film_ext"]
        ML1["Material Layer 1<br/>R₁, C₁"]
        ML2["Material Layer 2<br/>R₂, C₂"]
        IF["Interior Film<br/>R_film_int"]
    end

    subgraph "Zone"
        ZA["Zone Air Node<br/>C_zone = ρ·V·cp·mass_mult"]
    end

    OA --- EF --- ML1 --- ML2 --- IF --- ZA
    GND --- ML1

    subgraph "Inputs to Zone"
        HVAC["HVAC Sensible<br/>(from PortSlots)"]
        SOL["Solar Transmitted<br/>(window gains)"]
        INF["Infiltration<br/>(mass transfer)"]
        INT["Internal Gains<br/>(occupancy, loads)"]
    end

    HVAC --> ZA
    SOL --> ZA
    INF --> ZA
    INT --> ZA
```

**Key construction details:**
- Every zone's air capacitance takes the building's temperature capacitance multiplier (OS-HPXML's default 7), as EnergyPlus's `ZoneCapacitanceMultiplier:ResearchSpecial` does; furniture and partition mass are separate nodes
- Minimum capacitance floor of 1000 J/K prevents near-singularity
- Parallel resistances are combined: `R_parallel = (R₁·R₂)/(R₁+R₂)`
- Minimum capacitance clamping (`MIN_CAPACITANCE_J_K = 1000 J/K`) prevents degenerate nodes
- Pre-computed RC layers from OCHRE material database take priority over raw material properties

### State-Space Discretization

The continuous-time RC network `(A_c, B_c)` is discretized to `(A_d, B_d)` for numerical integration:

```
Continuous:  dx/dt = A_c·x + B_c·u
Discrete:    x[k+1] = A_d·x[k] + B_d·u[k]
Output:      y[k] = C·x[k] + D·u[k]
```

**Discretization methods:**
1. **Primary (ZOH):** `A_d = exp(A_c·dt)`, `B_d = A_c⁻¹·(A_d - I)·B_c` via LU factorization
2. **Fallback (Van Loan):** For singular `A_c`, uses augmented block-matrix exponential to avoid explicit inversion

Matrix exponential uses 13th-order Pade scaling-and-squaring approximation. Eigenvalue stability is checked for small networks (n <= 20): continuous Re(lambda) < 0, discrete |lambda| < 1.

### Thermal Solver Resolution (per timestep)

The `ThermalSolver::resolve()` method builds the input vector `u[k]` from multiple sources:

1. **Outdoor boundary conditions** -- dry-bulb temperature, ground temperature
2. **Exterior solar gains** -- per-surface absorbed solar (Perez tilted irradiance x absorptance x area)
3. **Exterior longwave radiation** -- live DOE-2 convection and an allocation-free safeguarded-Newton exterior skin solve in the signed cube-root coordinate, with zero-at-fixed-point semi-implicit damping of the state-dependent exterior skin flux
4. **Interior longwave radiation** -- under the default `accurate` profile, the exact-minus-linear T^4 StarMesh correction and dynamic ISO 15099 window interior convection run from populated interior-exchange metadata; under the provisional `fast` profile, baked 293.15 K linearized StarMesh conductances and the static U-factor window film run with empty exact metadata
5. **Window transmitted solar** -- beam + diffuse with EnergyPlus IAM correction per glazing
6. **Infiltration & ventilation** -- ASHRAE wind-stack model, ELA, or ACH method; HRV/ERV recovery
7. **Equipment sensible contributions** -- from `PortSlots` thermal accumulators
8. **Ideal HVAC** -- optional back-calculation of capacity needed to hold setpoint

Integrates `x[k+1] = A_d·x[k] + B_d·u[k]` and extracts zone temperatures via output mapping `y = C·x`.

Full implementation details — RC construction, discretization, per-timestep resolve flow, and planned improvements:

| Topic | Document |
|-------|----------|
| Thermal solver implementation, input application, planned Crank-Nicolson migration | [Thermal Envelope Solver](thermal-envelope-solver.md) |

---

## Physics Fidelity Profiles

`hares_input::PhysicsProfile` is the closed two-variant profile enum
(`Accurate`, the default, and `Fast`, the explicit provisional and
unadvertised opt-in), carried on `SimulationConfig.physics_profile` beside
`strict_envelope_lut`.
In a `SimulationConfig` TOML document it is spelled top-level
`physics_profile`; a dwelling or manifest TOML wraps it as
`[simulation].physics_profile`. It defaults to `accurate` when absent, rejects
unknown tokens naming both accepted labels, and always serializes explicitly.
There is no environment, CLI, feature-flag, HPXML,
override, or global selector. The profile travels as one identity through
config, run provenance, replay exports, dwelling checkpoints, fleet
snapshots, and golden manifests/headers; the input schema version is
unchanged.

### The single `PhysicsPlan` seam

One private `PhysicsPlan` in `hares-core` (beside `SolverInputs` and
`build_default_solvers`) maps the requested profile and experimental
interior-longwave method to explicit solver wiring once at assembly. It owns
Schur target selection, outer adjacent-face maps, window glass-node columns,
exact metadata population, fail-closed post-build validation, and the
effective `ResolvedPhysics` read-back. The solver hot path stays
profile-agnostic and branches only on metadata emptiness or active flags
(`has_nonlinear_interior_exchange()`, `interior_exchange.is_active()`); there
is one solver and no duplicated Fast/Accurate implementation. Accurate
populates all eligible exact metadata and fails closed on missing wiring;
Fast explicitly keeps the slab-only primary-interior Schur/Norton targets, no
outer Schur maps, no window glass-node columns, empty interior-exchange
metadata, frozen ASHRAE Simple orientation films, baked 293.15 K linearized
StarMesh longwave, and a static U-factor window film, and fails closed if
exact metadata appears under Fast. Exact-only construction vectors, response
bases, and scratch are trimmed when no nonlinear interior exchange is active,
so Fast performs no per-step exact work and no steady-state allocation beyond
the base plumbing. `ResolvedModel.physics` reads the built solver's effective
models from metadata after validation; zero-eligible categories report their
effective linearized/frozen/static fallback while keeping the requested
profile token, and the experimental ScriptF arm reports readback-only
`experimental_script_f` / `script_f_experimental` and refuses checkpointing.
Fast remains provisional and unadvertised: the committed measured validation
envelope records legitimate cases above the pre-registered ceilings and the
paired resource campaign does not pass every affected wall/RSS comparison, so
Fast makes no BESTEST, A3, EnergyPlus-parity, or performance claim. The full
equations, Fast simplification scope/limitations, committed measured validation
results, and the pre-registered ceilings live in
[`docs/PHYSICS_DECISIONS.md`](PHYSICS_DECISIONS.md) and
[`docs/validation.md`](validation.md).

### Checkpoint v45 profile identity and raw snapshot asymmetry

`DwellingCheckpoint` carries a required top-level `physics_profile` with no
serde default, populated from the saving dwelling's `SimulationConfig`.
Validation runs the format-version check and then the profile check
immediately, before thermal validation or any mutation, on load, prepare,
restore, segmented continuation, Python restore, and fleet snapshot restore.
A cross-profile restore fails closed with `HaresError::InvalidState` naming
the building, both profiles, and the remediation; a same-profile full
checkpoint restore stays bitwise and re-saves the same checkpoint.
`CHECKPOINT_VERSION` is `45`,
while `THERMAL_SNAPSHOT_SCHEMA_VERSION` stays `11`, the fleet frame
`ENVELOPE_VERSION` stays `4`, and the runtime sidecar stays `2`. Experimental
ScriptF refuses checkpoint save/load/prepare/restore earlier with
`InvalidState`. The raw schema-11 `ThermalSnapshot` window-column migration
is intentionally asymmetric (a Fast raw snapshot into Accurate is zero-filled
and accepted as legacy; an Accurate raw snapshot into Fast fails on input
length), not a bidirectional cross-profile rejection; the checkpoint's
profile gate is the compatibility boundary and no legacy checkpoint
compatibility across profile layouts is claimed.

### Fleet homogeneity

One aggregating fleet carries one physics profile. `Fleet::from_buildings`,
`SteppableFleet::from_configs`, `from_parsed_inputs`, and `try_from_prepared`
run a deterministic two-phase check that scans profiles before partial
preparation errors and reports the first differing pair with typed
`FleetError::HeterogeneousPhysicsProfiles` naming both homes and both
profiles (Python `ValueError`). Python wrappers and multi-dwelling gym/vector
runtimes that aggregate one result follow the same rule; `VecDwellingGymEnv`
is explicitly exempt because its independent env instances are not
aggregated, and mixed-profile rule sets can never be silently filtered. Separate
fleets may use different profiles. `Fleet::from_resstock` accepts an optional
`PhysicsProfile` (`None` resolves to the default) and threads it through
`resstock_sim_config` to every built home, including the golden adapter;
every home's live mutation, warm-up, and design-day inherits that one
profile, and `SimulationPlan` carries one config/profile across segments.

### Golden manifest and header contract

`GoldenDoc` (`tools/frame_golden`) requires an explicit `physics_profile`
with no serde default and no golden format version field. Dwelling and fleet
manifests require the raw `[simulation].physics_profile` key (rejecting a
top-level key), while `resstock_fleet` requires the top-level key (rejecting
`[simulation]`); `SIMULATION_KEYS` mirrors the `SimulationConfig` field list
and a no-default accessor returns the validated profile. Compare, Delta,
`compare_all_one`, and `capture::materialize` check the golden header's
profile against the manifest's before any simulation, frame digest, or file
write, failing with typed `FrameGoldenError::PhysicsProfileMismatch` naming
the golden path, header profile, and manifest profile. All twelve Accurate
manifests and headers explicitly declare `accurate`, and three Fast manifests
and headers explicitly declare `fast`; all fifteen compare bitwise identical
under `frame_golden compare-all` (fourteen in the default lane and
`full_year_900s_dst` in the `-F dst` lane).

### Validation harness and CI

`tests/profile_validation.rs` (with
`tests/profile_validation/{corpus.rs,metrics.rs,envelope.rs}`) holds the
two-profile validation kernel, corpus discovery and SHA-256 fingerprints,
declared-envelope serde I/O, short paired integration and invariant runs, and
the explicitly ignored full annual A/B/C release/manual gate.
`tests/fixtures/profile-validation/fast-envelope.json` is the committed
declared envelope with corpus fingerprints, profile-contract version, build
identity, date, observed maxima, and the recorded ceiling verdict. The CI job
`physics-profile-validation` runs the metric unit tests, envelope integrity
checks, and short paired runs on pull requests; the ordinary `golden` job runs
`frame_golden compare-all` across all twelve Accurate and three Fast manifests
in the default and `-F dst` lanes.

---

## Domain Solver Extensibility

All physics solvers implement a common trait, allowing custom domains to be injected at runtime:

```mermaid
classDiagram
    class DomainSolver {
        <<trait, Send + Sync>>
        +domain_id() DomainId
        +resolve(&mut self, ports, env, dt) DomainUpdate
    }

    class ThermalSolver {
        -model: StateSpaceModel
        -x: DVector~f64~
        +resolve() DomainUpdate
    }

    class ElectricalSolver {
        +resolve() DomainUpdate
    }

    class HumiditySolver {
        +resolve() DomainUpdate
    }

    class FluidSolver {
        +resolve() DomainUpdate
    }

    class CustomSolver {
        <<user-defined>>
        +resolve() DomainUpdate
    }

    DomainSolver <|.. ThermalSolver : DomainId=0
    DomainSolver <|.. ElectricalSolver : DomainId=1
    DomainSolver <|.. HumiditySolver : DomainId=2
    DomainSolver <|.. FluidSolver : DomainId=3
    DomainSolver <|.. CustomSolver : DomainId=N
```

Each solver returns a `DomainUpdate` containing zone state changes and optional custom payloads. Updates feed back into `EnvironmentState.custom_domains` for the next timestep.

---

## Fleet Simulation

`hares-fleet` enables parallel simulation of building portfolios:

```mermaid
graph TD
    META["ResStock Metadata CSV"] --> Fleet["PyFleet::from_resstock()"]
    BUILDINGS_DIR["Unpacked Buildings Directory"] --> Fleet
    WX_DIR["Weather Directory"] --> Fleet

    Fleet --> |"chunks of homes, Rayon par_iter"| D1["Dwelling 1"]
    Fleet --> |"chunks of homes, Rayon par_iter"| D2["Dwelling 2"]
    Fleet --> |"chunks of homes, Rayon par_iter"| D3["Dwelling N"]

    D1 --> R1["PeriodReducer<br/>(fleet report callback)"]
    D2 --> R2["PeriodReducer<br/>(fleet report callback)"]
    D3 --> R3["PeriodReducer<br/>(fleet report callback)"]

    R1 --> AGG["Streaming ordered fold<br/>(entry order, chunk-bounded)"]
    R2 --> AGG
    R3 --> AGG
    AGG --> OUT["PyFleetResult<br/>aggregate + covered_weight + homes"]
```

Each dwelling's simulation state is independent and no dwelling mutates another's state, enabling parallel scaling with Rayon thread pools. Parsed inputs and bounded weather/forcing caches may be shared across dwellings through synchronized single-flight caches, which deduplicate parsing and block materialization without introducing order-dependent simulation state.

A fleet aggregates one physics profile: mixed-profile configs are rejected
before any home builds and before partial preparation errors are returned,
with `FleetError::HeterogeneousPhysicsProfiles` (Python `ValueError`) naming
the first differing pair of homes and profiles.
`Fleet::from_resstock(..., physics_profile: Option<PhysicsProfile>)` resolves
`None` to the default and threads the single profile into every home's
simulation config; separate fleets may carry different profiles, and
`SimulationPlan` keeps one profile across its segments. The full homogeneity
contract and the `VecDwellingGymEnv` exemption are described under
"Physics Fidelity Profiles" above.

---

## Python Interface

PyO3 bindings expose three interaction modes:

```mermaid
graph TD
    subgraph "Python API"
        PD["PyDwelling"]
        PF["PyFleet"]
        PG["batch_step_py (RL Gym)"]
    end

    subgraph "Single Dwelling"
        PD -->|"from_hpxml()"| Init["Parse HPXML + EPW + Schedule"]
        Init --> DW["Dwelling"]
        PD -->|"simulate()"| Full["Full horizon → RunResult"]
        PD -->|"step()"| Step["Single timestep → Dict"]
        PD -->|"apply_control()"| Ctrl["Queue ControlSignal"]
    end

    subgraph "Fleet"
        PF -->|"from_resstock()"| Fleet2["Load building portfolio"]
        PF -->|"simulate(n_threads)"| Par["Parallel Rayon execution"]
    end

    subgraph "RL Environment"
        PG -->|"batch_step_py(actions)"| Batch["Vectorized step for gymnasium"]
    end
```

| Method | Description |
|--------|-------------|
| `SimulationConfig(..., physics_profile="accurate")` | Select the physics fidelity profile (`"accurate"` default or provisional, unadvertised `"fast"`); carried in TOML, provenance, replay, pickle, and checkpoint identity |
| `PyDwelling.from_hpxml(hpxml, schedule, weather, **kwargs)` | Construct dwelling from HPXML, schedule, and weather inputs |
| `PyDwelling.resolved_model()` | Read back the built model including `physics` as a `ResolvedPhysicsDict` (`profile`, `interior_longwave`, `interior_convection`, `window_interior_convection`) |
| `PyDwelling.simulate()` | Run full simulation horizon, return the run's `RunResult` (read the frame off `result.reports[i].table()`) |
| `PyDwelling.step()` | Advance one timestep, return telemetry dict |
| `PyDwelling.apply_control(name, signal)` | Queue control signal for next step |
| `PyFleet.from_resstock(metadata, buildings_dir, weather_dir, physics_profile="accurate")` | Load building portfolio under one explicit profile |
| `PyFleet.simulate(report, n_threads, chunk_size)` | Chunked parallel simulation, the streaming ordered fold into `FleetResult` |

---

## Data Flow Summary

```mermaid
graph TB
    subgraph "Input Files"
        HP["HPXML<br/>(building geometry)"]
        EPW["EPW<br/>(weather)"]
        SCHED["CSV<br/>(schedules)"]
        DEF["Defaults<br/>(equipment curves)"]
    end

    subgraph "Parsing (hares-input)"
        HP --> Building
        EPW --> Weather["WeatherTimeSeries"]
        SCHED --> Schedule["ScheduleTimeSeries"]
        DEF --> Curves["BiquadraticCoefficients"]
    end

    subgraph "Construction (hares-core)"
        Building --> EM["EnvironmentManager"]
        Weather --> EM
        Schedule --> EM
        Building --> SB["SolverBuilder"]
        SB --> Solvers["Domain Solvers"]
        Building --> ER["EquipmentRegistry"]
        Curves --> ER
        ER --> Equip["Vec&lt;Box&lt;dyn Equipment&gt;&gt;"]
    end

    subgraph "Simulation Loop"
        EM --> |"EnvironmentState"| LOOP["Timestep Pipeline"]
        Equip --> |"step()"| LOOP
        Solvers --> |"resolve()"| LOOP
        LOOP --> |"DomainUpdate"| EM
    end

    subgraph "Output"
        LOOP --> REC["StreamingRecorder"]
        REC --> PARQUET["Parquet / CSV"]
        REC --> METRICS["SimulationResults<br/>(energy, peak, comfort)"]
    end
```

---

## Hot-Path Memory & Performance Architecture

The simulation loop executes ~525,600 timesteps per simulated year (at 60s resolution). Every per-timestep allocation compounds into significant overhead at fleet scale. HARES uses a combination of **pre-allocated buffer reuse**, **zero-copy indexed access**, and **lazy iteration** to achieve near-zero allocation in the hot path.

### Thermal Solver: Buffer Swap Pattern

The thermal solver owns pre-allocated `DVector<f64>` buffers for the state-space input vector `u[k]` and previous input `last_u`:

```mermaid
graph LR
    subgraph "Per-Timestep (zero allocation)"
        SWAP["std::mem::replace(&mut u_buf, empty)"] --> ZERO["u.fill(0.0)<br/>(in-place zero)"]
        ZERO --> BUILD["apply_outdoor_inputs()<br/>apply_solar_inputs()<br/>apply_port_convective_inputs()<br/>... (direct u[idx] += gain)"]
        BUILD --> STEP["x_next = A_d·x + B_d·u"]
        STEP --> STORE["self.last_u.clone_from(&u)<br/>self.u_buf = u (move back)"]
    end
```

- `u_buf` is **swapped out** via `std::mem::replace()` (move semantics, no copy)
- Zeroed in-place with `fill(0.0)` rather than allocating a new vector
- Input application methods write directly to `u[idx]` via pre-computed index maps
- After the step, the buffer is moved back for next-timestep reuse
- `last_u` stores the previous input for ideal HVAC capacity back-calculation

### Port Accumulators: Pre-Sized Fixed Arrays

`PortSlots` are allocated once at dwelling initialization and zeroed in-place each timestep:

```rust
pub struct ThermalAccumulator {
    pub zone: ZoneId,
    pub sensible_gain_w: f64,
    pub latent_gain_w: f64,
    pub sensible_by_category: [f64; THERMAL_CATEGORY_COUNT],  // stack array, no heap
}

impl PortSlots {
    pub fn zero(&mut self) {
        for t in &mut self.thermal { t.zero(); }  // field-by-field reset
        self.electrical.zero();
        self.fuel.zero();
        // ...
    }
}
```

- Per-zone thermal category breakdowns use **fixed-size stack arrays** (`[f64; THERMAL_CATEGORY_COUNT]`), not `Vec`
- `zero()` resets scalars and arrays in-place without deallocation
- Equipment locates its zone accumulator via `iter_mut().find()` (small N, typically 1-4 zones)

### Weather & Schedule: Column-Major Indexed Lookup

Time-series data is stored column-major with O(1) per-field access:

```rust
// Weather: source rows are one Vec<f64> per field; the environment reads the
// canonical resampled row (materialized or computed from a lazy hourly block)
let weather_row = resampled_weather.row_at(weather_idx);

// Schedule: source columns stay allocated; the retained payload is refilled
let schedule_payload = state.domains.schedule.payload_mut();
schedule_payload.clear();
schedule_payload.extend(self.schedule.columns.iter().map(|col| col.get(held_row)));
```

- Weather fields (dry-bulb, humidity, irradiance, wind) are separate contiguous arrays for cache locality; sub-hourly runs cache at most four 900-row lazy weather blocks and four 900-row lazy forcing blocks per grid
- Schedule values refill one retained payload `Vec` per timestep; generated sub-hour schedules store compact hourly rows and expand through zero-order hold
- Typical-year weather wraps through the source's calendar addressing for multi-year simulations; actual-year runs enforce the file's dated coverage

### Solar Irradiance: Lazy per-Surface Computation

Perez tilted irradiance is computed **only for surfaces defined in this building**, not all possible orientations. The projection plan evaluates each unique orientation once, scatters it to the building's surfaces, and reuses the irradiance allocation through a buffer swap:

```rust
self.solar_irradiance_buf.clear();
// Evaluate the plan's unique orientations and push each surface's projection.
std::mem::swap(
    &mut state.weather.solar_irradiance,
    &mut self.solar_irradiance_buf,
);
```

The thermal solver then iterates only these surfaces through the pre-built projection plan.

### Pre-Computed Config Indices

All mapping from semantic identifiers to matrix positions is resolved at initialization:

| Index Map | Type | Purpose |
|-----------|------|---------|
| `outdoor_temp_input_indices` | `Vec<usize>` | B-matrix columns for outdoor boundary conditions |
| `solar_input_indices` | `HashMap<SurfaceId, usize>` | B-matrix columns for per-surface solar injection |
| `zone_sensible_input_indices` | `HashMap<ZoneId, usize>` | B-matrix columns for zone heat injection |
| `zone_output_indices` | `HashMap<ZoneId, usize>` | C-matrix rows for zone temperature extraction |

These are built once from the HPXML/RC network topology and remain read-only during simulation. No string parsing or dynamic lookup occurs in the hot path.

### Latent Gain Buffer: HashMap Zero-and-Swap

The humidity solver uses the same swap pattern as the thermal solver:

```rust
let mut latent_by_zone = std::mem::take(&mut self.latent_buf);
latent_by_zone.clear();  // resets without deallocating bucket storage
// ... accumulate per-zone latent gains ...
self.latent_buf = latent_by_zone;
```

### Exterior Surface Skin Solve

The exterior longwave pass derives each eliminated-skin seed deterministically
from the persisted warm surface temperature and current outdoor air
temperature:

```rust
let warm_surface_temp_c = self.exterior_surface_temps[i];
let y_guess = libm::cbrt(warm_surface_temp_c - air_temp_c);
let outcome = solve_exterior_skin(
    &balance,
    &skin_step_env,
    y_guess,
    cached_guess_point,
)?;
```

An exact-input skin point and outcome memo skips recomputation only when the
environment bits, node temperature bits, and persisted warm surface temperature
bits all repeat. Its presence cannot change the certified result, so a
fresh-process checkpoint restore reproduces the continuous trajectory bitwise.
Local Newton attempts, with a second refinement when the first tolerance
bracket misses, certify nearby roots with tolerance-width brackets. When they
cannot certify promptly, an early-certified Newton continuation reuses those
evaluated points and mirrors the full-bracket iteration sequence, evaluating
only the lower wide-bracket endpoint to establish bracket orientation; if it
cannot certify, the certified `[-100, 200] C` bracket is solved with the
analytic residual and derivative including live DOE-2 convection,
`x_tol = 1e-10 K`, and a bisection fallback at
the zero-difference cube-root singularity. Solves fail closed with surface and
context on unbracketable or non-converged inputs. Direct-node surfaces bypass
the root solve, evaluate the live coefficient with pinned deterministic
`libm::cbrt`, and add the live convection delta explicitly to their node input.
The hot loop performs zero heap allocations and never rebuilds the A-matrix.

### Allocation Summary

| Component | Init-Time Allocation | Per-Timestep Allocation |
|-----------|---------------------|------------------------|
| Thermal solver `u_buf` | 1x DVector | 0 (swap + zero in-place) |
| Thermal solver `last_u` | 1x DVector | 0 (clone_from reuses capacity) |
| Thermal solver `latent_buf` | 1x HashMap | 0 (take + clear) |
| Port accumulators | 1x per zone/loop | 0 (zero in-place) |
| Weather/forcing lookup | source columns at parse time; bounded lazy block caches | 0 on cache hits; bounded block builds on misses |
| Schedule payload | column Vecs and retained domain payload | 0 in steady state (clear + extend reuses capacity) |
| Solar irradiance | surface list and projection plan at init | 0 in steady state (buffer swap) |
| Config index maps | HashMaps at init | 0 (read-only) |

Exact-only interior-exchange vectors, response bases, and scratch are sized
only when `has_nonlinear_interior_exchange()` is active; under the
provisional, unadvertised `fast` profile those allocations are zero-length or
skipped, and the per-step path still allocates nothing in steady state.

---

## Key Design Principles

1. **Environment as immutable input** -- Equipment and solvers observe the world through `EnvironmentState`; no component knows about file formats
2. **Ports as the sole communication channel** -- No direct references between equipment models and solvers; all interaction via typed `PortContribution` accumulation
3. **Stage-ordered execution** -- Causal ordering (Independent -> Electrical -> Thermal -> Envelope Resolution) prevents circular dependencies
4. **Capability-gated control** -- Control signals are type-safe and validated against equipment capabilities before dispatch
5. **SI units internally** -- All physics computed in SI (W, kg/s, K, m); unit conversions only at I/O boundaries
6. **Zero steady-state hot-path allocation** -- Pre-allocated buffer swap, fixed-size stack arrays, column-major indexed lookup, lazy per-surface computation
7. **Deterministic & checkpointable** -- ChaCha8 RNG seeding, postcard-serializable equipment state, full checkpoint/restore support
8. **Extensible solvers** -- Custom `DomainSolver` implementations can be registered at runtime without modifying core
9. **One profile-to-metadata seam** -- `PhysicsPlan` resolves the requested `PhysicsProfile` into explicit solver metadata at assembly; the hot path stays profile-agnostic and branches only on metadata emptiness/active flags
10. **Fleet parallelism** -- Dwelling simulation state is independent; Rayon enables parallel scaling across cores. Parsed inputs and bounded weather/forcing caches may be shared across dwellings and are synchronized
