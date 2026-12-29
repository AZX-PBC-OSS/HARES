# Control System & Demand Response

[Back to Architecture](../architecture.md)

**Source**: `crates/hares-control/src/`, `crates/hares-types/src/control_signal.rs`

## Control Architecture

```mermaid
graph TD
    subgraph "External Controllers"
        PY["Python API<br/>(apply_control, queue_end_use_control)"]
        RL["RL Agent<br/>(batch_step_py)"]
        OCHRE_C["OCHRE Compat Layer<br/>(ochre_signal_to_control)"]
    end

    subgraph "Dispatch"
        Q["ControlDispatcher<br/>(VecDeque queue)"]
    end

    subgraph "Routing"
        NAME["ByName<br/>(specific equipment)"]
        USE["ByEndUse<br/>(broadcast to category)"]
    end

    subgraph "Gating"
        CAP["ControlCapabilities<br/>numeric bounds<br/>remote DR addressability"]
    end

    subgraph "Equipment"
        EQ["apply_signal()<br/>(equipment-specific handler)"]
    end

    PY --> Q
    RL --> Q
    OCHRE_C --> Q
    Q --> NAME
    Q --> USE
    NAME --> CAP
    USE --> CAP
    CAP -->|"supported"| EQ
    CAP -->|"unsupported"| WARN["Warning<br/>(non-fatal)"]
    CAP -.->|"valid active DR broadcast on not-addressable HVAC"| SKIP["Structured expected non-delivery<br/>(no warning, counted per step)"]
```

### Dispatch Queue

- `ControlDispatcher` uses `VecDeque<DispatchRequest>` drained each timestep
- Dispatch occurs after environment update, before equipment execution
- `Equipment::apply_control()` returns `Err` for unsupported signals; the dwelling records a non-fatal warning when a queued signal is rejected during dispatch (simulation continues)

### Routing Modes

- **ByName**: targets a specific equipment instance (e.g., `"Garage Battery"`)
- **ByEndUse**: broadcasts to ALL equipment with matching `EndUse` (e.g., all batteries), filtered for zone-scoped signals to the equipment units that serve the named zone

Statically supported, numerically valid broadcast `ByEndUse` active
demand-response signals treat an explicitly not-addressable HVAC unit as
structured expected non-delivery: the unit is skipped without incrementing
`rejected_control_signals` or emitting a warning, does not enter the
cross-pass priority ledger (so a later
lower-priority local control still reaches it), and increments the transient
per-step `DwellingTelemetry.dr_non_addressable_signals` count (also exposed as
`dr_non_addressable_signals` and per-equipment `remote_dr_addressable[Name]`
observation channels). Queued unvalidated named `ByName` dispatch to such a
unit remains an explicit rejection with a warning (and named validation fails
closed with `HaresError::Control`), while the remote DR addressability gate
always permits an effective `Normal` release on equipment that otherwise
supports the signal.

### Dwelling API

```rust
dwelling.apply_control(name, signal)              // queue by instance name
dwelling.queue_end_use_control(end_use, signal)   // queue by category
dwelling.queue_dispatch(request)                   // queue raw DispatchRequest
dwelling.set_price_signal(signal)                  // stored for controller access
dwelling.hvac_controller(name)                     // live HVAC controller metadata and configured band
dwelling.update_hvac_controller(name, update)      // atomically update one thermostat-owning unit
dwelling.update_all_hvac_controllers(update)       // atomically update every thermostat-owning unit
```

HVAC controller updates validate every target before any unit mutates and filter out targets already in the requested state. An effective change returns `true`/the changed count, refreshes the affected `ResolvedEquipment.hvac_controller` entries on `resolved_model()`, and records `ReplayBlocker::EquipmentChanged`; a no-op returns `false`/`0` without recording a blocker. Live controller mutation changes only controller metadata and, when named, the configured switching band: thermal and electrical solver state, RNG, clock, schedules, setpoints, active event bands, and active demand-response state are not perturbed.

## Capability Gating

28 capabilities as `u32` bitflags:

| Capability | Signal |
|-----------|--------|
| `POWER_SETPOINT` | `PowerSetpoint` |
| `SOC_TARGET` | `SOCTarget` |
| `THERMAL_SETPOINT` | `ThermalSetpoint` |
| `HUMIDITY_SETPOINT` | `HumiditySetpoint` |
| `POWER_LIMIT` | `PowerLimit`, `ChargePowerLimit` |
| `MODE_OVERRIDE` | `ModeOverride`, `ModeOverrideRelease` |
| `DUTY_CYCLE` | `DutyCycle` |
| `LOAD_FRACTION` | `LoadFraction` |
| `GRID_CONNECT` | `GridConnect` |
| `SELF_CONSUMPTION` | `SelfConsumption` |
| `DEMAND_RESPONSE` | `DemandResponse` |
| `PROTOCOL_NATIVE` | `ProtocolNative` |
| `CURTAILMENT_PERCENT` | `CurtailmentPercent` |
| `REACTIVE_SETPOINT` | `ReactiveSetpoint`, `ReactiveModeRelease` |
| `POWER_FACTOR_SETPOINT` | `PowerFactorSetpoint` |
| `INVERTER_PRIORITY_MODE` | `InverterPriorityMode` |
| `IDEAL_CAPACITY` | `IdealCapacity` |
| `THERMAL_SETPOINT_DELTA` | `ThermalSetpointDelta` |
| `IDEAL_CAPACITY_MODE_OVERRIDE` | `IdealCapacityModeOverride` |
| `EV_PLUG_IN` | `EvPlugIn` |
| `EV_DRIVE` | `EvDrive` |
| `EV_AWAY_CHARGE` | `EvAwayCharge` |
| `EV_SET_READY_BY` | `EvSetReadyBy`, `EvClearReadyBy` |
| `EVENT_DELAY` | `EventDelay` |
| `MAX_CAPACITY_FRACTION` | `MaxCapacityFraction` |
| `NON_HVAC_ZONE_INPUT` | `NonHvacZoneInput` |
| `USAGE_MULTIPLIER` | `UsageMultiplier` |
| `ZONE_SCOPED_CONTROL` | `IdealCapacityForZone`, `ZoneThermalSetpoint`, `ZoneThermalSetpointDelta`, `ZoneModeOverride` |

The four zone-scoped variants target one head zone of a multi-zone unit and require `ZONE_SCOPED_CONTROL` alongside their unscoped family bit: `IdealCapacityForZone` also requires `IDEAL_CAPACITY`, `ZoneThermalSetpoint` also requires `THERMAL_SETPOINT`, `ZoneThermalSetpointDelta` also requires `THERMAL_SETPOINT_DELTA`, and `ZoneModeOverride` also requires `MODE_OVERRIDE`. A `ByEndUse` broadcast carrying a zone-scoped signal reaches only the equipment units that serve the named zone (`serves_hvac_zone`); named targets still require the unit to serve the zone at apply time. Cross-pass priority conflict detection is zone-scoped too: two zone-scoped signals on the same equipment conflict only when they name the same zone, while an unscoped signal conflicts with any zone-scoped signal on that equipment.

Equipment declares capabilities at initialization. `apply_control()` validates the signal's required capability, central numeric bounds, and remote DR addressability in that order before dispatching to `apply_signal()`. Rejection is binary: supported (continues) or unsupported (returns Err).

`ControlSignal::NonHvacZoneInput` is retained for legacy compatibility. Built-in HVAC runs solver-driven load-to-setpoint control at every timestep, so it accepts the signal as a documented no-op while preserving the `NON_HVAC_ZONE_INPUT` capability and validation; custom equipment can still consume the per-zone share.

### Reactive Control Signals

The reactive control signals act on capable equipment (PV, battery, and EV; see [power-factor.md](power-factor.md) for the full model):

| Signal | Semantics | Accepts On |
|--------|-----------|------------|
| `ReactiveSetpoint { var }` | Direct var setpoint. Positive = absorbing (inductive), negative = supplying (capacitive). Passed through as-commanded with no sign flip. | PV, Battery, EV |
| `PowerFactorSetpoint { power_factor }` | Sets displacement power factor in (0, 1]. Selects the explicit power-factor authority and clears the `q_setpoint_var` override (to `None`). | PV, Battery, EV |
| `PowerSetpoint.reactive_power_var: Some(q)` | Var command embedded in the power setpoint; any `Some(q)`, including `Some(0.0)`, arms the same absolute override as `ReactiveSetpoint` (a commanded zero forces Q = 0 over a pf < 1 baseline). `None` leaves the reactive state untouched. | PV, Battery, EV |
| `ReactiveModeRelease` | Drops a latched external Q or PF override and returns to autonomous reactive control (the configured Volt-VAR curve when there is one, the baseline power-factor curve otherwise). | PV, Battery, EV |
| `InverterPriorityMode { priority }` | Pins the VA-circle priority (`Watt`, `Var`, or `Cpf`) for the live inverter. | PV, Battery, EV |

**EV accepts the reactive control paths** with the same smart-inverter var-control semantics as the battery: external Q over explicit power factor over autonomous response, signed Q on port/CoreOutput/telemetry, and the grid-code voltage response with profile-driven or runtime-pinned priority. The EV is an inverter-coupled DER (V2G/V2L) where IEEE 1547-2018 / SAE J3072 require reactive capability. Default `power_factor=1.0` (PFC unity baseline) produces Q=0, preserving bit-identical real power for pre-reactive simulations when no voltage response or explicit priority is configured. See [ev.md](ev.md) for config fields and [power-factor.md](power-factor.md) for the full reactive model.

**Reactive mode release.** `ReactiveModeRelease` is the release form of the external-Q and power-factor signals: it carries no value, requires `REACTIVE_SETPOINT` (the capability shared with `ReactiveSetpoint`, whereas `PowerSetpoint(reactive_power_var=...)` requires `POWER_SETPOINT` and `PowerFactorSetpoint` requires `POWER_FACTOR_SETPOINT`), and asks the inverter to drop a latched external Q or PF override and return to autonomous reactive control with a bumpless transfer from the reactive power last delivered. PV, Battery, and EV implement the release. An equipment whose reactive-control handler does not implement the release refuses the signal at dispatch, which the dwelling records as a warning like any other unsupported signal. On the RL action path the same release is the optional discrete `release` column of a `ReactiveSetpoint` layout: `0` commands the row's `var`, `1` releases.

## OpenADR 3.0 Compatibility

### DRLevel Enum

```rust
pub enum DRLevel {
    Normal,          // No DR active
    Moderate,        // ~30% reduction
    High,            // ~60% reduction
    Critical,        // ~80% reduction
    GridEmergency,   // ~100% shed
}
```

### OpenADR Signal Mapping

| OpenADR Signal | HARES ControlSignal | Notes |
|---|---|---|
| SIMPLE (0-3) | `DemandResponse { level }` | Direct 1:1 mapping |
| LOAD_DISPATCH (kW) | `PowerSetpoint` / `PowerLimit` | Requires disaggregation |
| CHARGE_STATE_SETPOINT | `SOCTarget` | Battery/EV only |
| GRID_EMERGENCY | `DemandResponse::GridEmergency` | Full shed |
| ELECTRICITY_PRICE | `PriceSignal` (separate type) | Feeds controller, not equipment |
| EXPORT_PRICE | `PriceSignal` | Feeds controller, not equipment |
| GHG (carbon intensity) | `PriceSignal` | Feeds controller, not equipment |

### Equipment DR Responses

Each equipment type implements DR behavior independently:

**Water Heater example**:
| Level | Setpoint Offset | Load Fraction | Backup |
|-------|----------------|---------------|--------|
| Normal | 0C | 1.0 | Yes |
| Moderate | -3C | 1.0 | Yes |
| High | -6C | 0.8 | Yes |
| Critical | -10C | 0.5 | Yes |
| GridEmergency | 0C | 0.0 (full shed) | Locked out |

**Duration auto-revert**: the timer advances once per timestep, in the step's `step()` and never in `update_control` (which the thermal pipeline invokes in both Step 1c and Step 2a for non-HVAC and custom thermal equipment inheriting the default `prepare_control`, while HVAC cores override `prepare_control` to be non-committing and commit once in Step 2a): at the step's end for the units with no early return, and at the ventilation's on/off decision, ahead of its early returns. The duration is the wall-clock window the event covers, and the steps it sheds are the ones whose intervals overlap it: each of them dispatches under the event's level, and the release lands on the next step's control pass. `duration_s = None` means indefinite. The classes that keep this clock are the water heaters (tank and tankless), the indirect tank, the ventilation, the HVAC cores, the simple heating equipment (baseboard, furnace, boiler) and the battery and EV. A duration of zero names no step: the signal is legal, arrives as an event already over, and sheds nothing. A duration that is not a whole number of timesteps covers every step whose interval overlaps the window, and a partial final overlap sheds the step in full: a 90 s event at 60 s steps sheds the step it lands in and the step after, and the release lands on the step after the last one overlapped. A later `DemandResponse` supersedes a running command outright: its level applies and the countdown restarts from its own duration, so a resend extends the event, a shorter command ends it early, and `None` makes it indefinite.

### Control State Separation

DR state and transient control state are tracked independently:
```
dr_load_fraction     <- persistent DR state (from DemandResponse signal)
ctrl_load_fraction   <- transient signal (from LoadFraction, resets each step)
effective_fraction   = dr_load_fraction * ctrl_load_fraction
```

This allows overlapping control authorities without state corruption.

## Price Signals

Price signals are **separate** from `ControlSignal` -- they feed a Python controller that produces control signals:

```rust
pub struct PriceSignal {
    pub electricity_price: Option<f64>,   // $/kWh
    pub export_price: Option<f64>,        // $/kWh for export
    pub ghg_intensity: Option<f64>,       // kg CO2e/kWh
}
```

Architecture: `PriceSignal -> Python controller -> ControlSignal -> Equipment`

## OCHRE Compatibility Layer

**Source**: `crates/hares-control/src/compat.rs`

Translates OCHRE-style `HashMap<String, f64>` signals to typed `ControlSignal`:

| OCHRE Key | ControlSignal |
|---|---|
| `"Setpoint Temperature (C)"` | `ThermalSetpoint` |
| `"P Setpoint"` | `PowerSetpoint` |
| `"Duty Cycle"` | `DutyCycle` |
| `"Load Fraction"` | `LoadFraction` |
| `"SOC"`, `"Min SOC"`, `"Max SOC"` | Grouped `SOCTarget` |
| `"Self Consumption Mode"` | `SelfConsumption` |

SOC grouping: all three present -> `(target, min, max)`; only min+max -> `target=min`; only SOC -> `target=min=max`.

## Default Control Behavior

When no external signals are sent:
- **HVAC**: thermostat FSM evaluates zone_temp vs setpoint +/- deadband from config/schedule
- **Battery**: idles (no charge/discharge), respects hardware min/max SOC. At idle with `power_factor=1.0` (default), produces zero reactive power. Accepts `ReactiveSetpoint`, `PowerFactorSetpoint`, and `PowerSetpoint.reactive_power_var` for var control even while idle
- **Water Heater**: internal thermostat with configured deadband
- **PV**: generates at full capacity with configured inverter settings
- **EV**: charges per availability schedule and archetype
- **DR auto-revert**: existing DR timer decrements each step, reverts to Normal on expiration

## Python API

```python
from hares import ControlSignal, DRLevel, EndUse

# Factory methods
signal = ControlSignal.power_setpoint(active_power_w=5_000.0, reactive_power_var=None)
signal = ControlSignal.thermal_setpoint(heat_c=20.0, cool_c=25.0)
signal = ControlSignal.demand_response(level=DRLevel.High, duration_s=3600.0)

# Release a latched external reactive-power override
signal = ControlSignal.reactive_mode_release()

# From dict
signal = ControlSignal.from_dict({
    "type": "DemandResponse",
    "level": "Critical",
    "duration_s": 1800.0
})

# Dispatch
dwelling.apply_control("Battery #1", signal)
dwelling.queue_end_use_control(EndUse.HVAC_HEATING, signal)
```
