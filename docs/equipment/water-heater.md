# Water Heater Equipment Models

[Back to Architecture](../architecture.md)

**Source**: `crates/hares-equipment/src/water_heater/`

HARES models electric-resistance, gas, heat-pump, and indirect storage water heaters on a common stratified tank model, plus tankless/instantaneous heaters with no storage.

## Stratified Tank Model

**Source**: `water_heater/tank.rs`

### Node Discretization

- Configurable 1-12 nodes (default 6), vertical stacking: top=index 0 (hottest), bottom=index n-1 (coldest)
- 2-node special case: OCHRE's 1/3-2/3 volume split (top 1/3, bottom 2/3)
- General case: equal volume distribution
- Within-node mixing is instantaneous (ideal mixing)

### Inversion Handling

Temperature inversions (upper node < lower node) are corrected via PAV (piecewise average volumes) energy-conserving merge. Continues until profile is monotone non-increasing.

### Conduction & End-Cap Losses

- Inter-node vertical conduction: `Q = k * A / dx * dT`
- Per-node skin loss to ambient: `ua_w_per_k` is partitioned into a side-wall
  share and two end-cap shares whose sum is exactly `ua_w_per_k`; the side-wall
  share is spread across the nodes in proportion to node volume
- End-cap UA: with `ua_end_cap_w_per_k` unset, the area-weighted cylinder split
  gives `u_overall = ua_w_per_k / (2*a_top + a_side)` and
  `ua_end = u_overall*a_top`; with an explicit value it must be non-negative,
  finite and `2*cap <= ua_w_per_k` or construction fails closed. Both physical
  end caps attach to the top and bottom nodes, so a single-node tank carries
  `2*ua_end`
- Exterior side-wall jacket: `jacket_r_value_m2_k_w` (HPXML
  `<WaterHeaterInsulation><Jacket><JacketRValue>`) insulates the cylindrical
  side wall only, in parallel with the unjacketed end caps, fittings, and flue
  paths. The pre-jacket side-wall resistance is the factory foam (2-inch
  `Standard`, or 1-inch `ThinFuel` on fuel-fired tanks below EF 0.7) plus the
  interior and exterior surface films. On a tank whose effective whole-tank
  resistance exceeds that factory skin resistance (modern high-EF electric
  tanks), the pre-jacket side-wall conductance is capped at its area-weighted
  share of `ua_w_per_k`, so the adjusted UA stays strictly positive and below
  `ua_w_per_k` instead of going negative. A non-finite or negative UA or jacket
  R-value, or a non-finite or non-positive dimension or derived area, fails
  construction closed naming the offending field and value; a missing or zero
  jacket leaves `ua_w_per_k` bit for bit unchanged. The Python
  `GasWaterHeater`, `ElectricResistanceWH`, and `HeatPumpWH` wrappers expose
  these as `ua_w_per_k` (finite and positive) and `jacket_r_value_m2_k_w`
  (finite and non-negative).

### Draw Effect on Stratification

Positive displacement model: water drawn from top, mains injected at bottom. Each node recomputes temperature via volume overlap with shifted water column.

## Hot Water Demand

```mermaid
graph LR
    SCHED["Fixture Schedule<br/>(hot_water_fixtures column)"] --> TMV["Tempering Mixing Valve"]
    APP["Appliance Schedule<br/>(hot_water_clothes_washer and<br/>hot_water_dishwasher columns)"] --> TOTAL["Total Tank Draw<br/>(kg/s)"]
    MAINS["Mains Water Temp<br/>(Burch-Christensen)"] --> TMV
    TMV --> TOTAL
    TOTAL --> DRAW["Tank Draw<br/>(top out, bottom in)"]
```

- The tempered fixture draw and the wet appliances' untempered draw (each
  appliance's column normalized to its daily volume) are summed
- Tempered draw: mixing valve blends tank outlet with mains water to reach fixture temperature; the appliance draw bypasses the valve, the full hot withdrawal
- Two setpoints: `tempered_draw_temp_c` (~40.6C fixture) and `hot_draw_temp_c` (~51.7C dishwasher)
- Unmet load tracked when outlet < fixture setpoint
- Outlet temperature snapshotted pre-step to prevent same-step heat inflation
- Every storage water heater, the heat pump unit included, resolves the
  fixture draw and the mains temperature per step from its
  `draw_flow_rate_source` and `mains_temp_c_source` schedule columns, so the
  mains temperature tracks the weather (or the schedule) across the year
  instead of freezing at initialization
- All five water heaters apply the latched `UsageMultiplier` control signal
  to the fixture draw and the untempered appliance draw together once per
  step, before TMV mixing, the tank or tankless solve, the draw tracker, any
  fluid or thermal port contribution, and telemetry. A multiplier of `1.0`
  passes both streams through bitwise unchanged; non-finite draws, conversions,
  draw volumes or their hourly observer accumulation, tankless hot-side demand,
  or tankless fuel input fail closed before tank state mutates or a port is written

## Reactive Power

Water heaters with an electrical port carry `CoreCapabilities::REACTIVE` and report signed reactive power on port, CoreOutput, and telemetry. The indirect tank has no electrical port or reactive output. Per-family power factors are defined in the class-defaults table in [power-factor.md](./power-factor.md). The pre-existing port-vs-CoreOutput inconsistency (port had Q from ZIP but CoreOutput was `None`) is fixed; all three channels agree. Reactive power follows Rule R1: `Q = P · tan(acos(pf)) · reactive_base(V)` computed from the already-computed real power.

| WH Type | PF | Notes |
|---------|----|-------|
| Heat Pump WH | 0.97 | Blended on total (compressor + backup + fan) |
| Electric Resistance WH | 1.0 | Pure resistive, Q=Some(0.0) |
| Gas WH | 0.87 | Draft-inducer fan motor |
| Tankless / Gas Tankless | 1.0 | Control electronics only, Q=Some(0.0) |

Each water heater type carries its own checkpoint version. On models with
reactive output, `REACTIVE_POWER_KVAR` telemetry persists across save/load round-trips.

---

## Electric Resistance Water Heater

**Source**: `water_heater/resistance.rs`

### Heat Injection

- Upper element (node 0) + lower element (node n-1)
- **MasterSlave** mode (default): upper locks out lower while firing
- **Simultaneous** mode: both can fire concurrently
- Coarse-step (`dt >= 300 s`) ideal-capacity sizing targets
  `effective_setpoint_c(env)` for both elements, so demand-response setbacks
  and `UnavailablePeriods` freeze protection bound it; tempered-draw mixing
  reads the same committed setpoint

### Setpoint Ramp

`max_setpoint_ramp_rate_c_per_min` bounds how fast the tank setpoint follows
a commanded change. `update_control` previews the ramped setpoint without
mutating `setpoint_c` and, when a ramp rate is configured, restores the
element-on flags after evaluation so the thermal pipeline's two
`update_control` passes per step neither advance the setpoint nor alter prior
hysteresis state (with no ramp rate configured, `update_control` still updates
the element flags in place); `step` commits exactly one `rate * dt` step. A
`ThermalSetpoint` (and `thermal_release()`) moves the target immediately and
the setpoint ramps toward it, while demand-response setbacks and
`UnavailablePeriods` freeze protection act on the effective setpoint and
bypass the ramp. Coarse-step ideal-capacity sizing and the tempered-draw
mixing read the committed ramped setpoint.

### Branch-Circuit Adequacy

The optional `branch_circuit` config declares the dedicated circuit feeding the
elements: its `breaker_a` (required), `voltage_v`, `phase_count` (1 or 3) and
`continuous_derate`. At initialization and on every live electrical-service
change or checkpoint restore, the circuit is resolved against the candidate
service: an incompatible phase count or a voltage more than 5% from the
service's valid branch voltage (its phase voltage, or on a three-phase wye
service with a single-phase branch, within 5% of either the line-to-neutral
or line-to-line service voltage) fails the build, aborts the live mutation, or
rejects the restore, leaving the dwelling unchanged. In Simultaneous mode a combined
element draw above `voltage * breaker_a * derate` (times `sqrt(3)` for a
three-phase branch) raises a warning through `Dwelling::take_warnings()` at
initialization and on a branch-relevant service change; an ampacity-only
`upgrade_panel` emits no duplicate warning because the branch voltage, phase,
standard and limit are unchanged. The restored heater state is validated
against the checkpoint's electrical service, and restore validation discards
its staged warnings so the resumed run's warning log matches the checkpoint's
saved log.

In Simultaneous mode, when `branch_circuit` is absent, an NEC service falls
back to the residential default (30 A, single phase, 80% derate at the
service's phase voltage, 5,760 W on the default 240 V split-phase service) and
warns above it; an IEC service has no default breaker rating, so the run warns
that adequacy is unverified instead of inventing one.

### Port Interactions

```mermaid
graph LR
    WH["Resistance WH"]
    WH -->|"upper + lower element"| EL["Electrical Port"]
    WH -->|"jacket loss"| TH["Thermal Port<br/>(Zone)"]
    WH -->|"draw flow"| FL["Fluid Port<br/>(DHW Loop)"]
```

## Gas Water Heater

**Source**: `water_heater/gas.rs`

### Combustion Model

- Burner input: configurable thermal capacity (default 11 kW)
- Efficiency: constant AFUE or polynomial `eta(PLR) = c0 + c1*PLR + c2*PLR^2`
- Flue losses: `flue_loss = gross_heat * flue_loss_fraction` (exits building, default 10%)
- Tank heat: `gross - flue_loss`; the jacket portion is reported separately as
  `tank.skin_loss_w() * skin_loss_fraction`, where `skin_loss_fraction` is
  classified from the raw EF/UEF (OCHRE cutoffs: `< 0.7` gives `0.64`,
  `< 0.8` gives `0.91`, otherwise `0.96`), falling back to the burner
  conversion efficiency only when neither is present
- Standing pilot: opt-in. An unconfigured unit (neither `pilot_power_w` nor
  `ignition_type`) burns no pilot, and electronic-ignition spellings select
  0 W; an explicit `ignition_type = "standing pilot"` (or `"pilot"`) selects
  450 Btu/h (~131.9 W). A `pilot_fraction_to_tank` share (default: the
  burner's net conversion efficiency to the tank,
  `burner_efficiency * (1 - flue_loss_fraction)`) heats the tank; the
  remainder exits through the central flue as `pilot_heat_to_flue_w`, not
  into the zone. The high-limit cutout extinguishes the pilot with the
  burner.

### Draft-Inducer / Power-Vent Fan

`fan_power_w` (config; default `None` → 0 W = atmospheric vent, no blower)
sets the electric draw of the draft-inducer or power-vent blower while the
burner fires. Typical power-vent blowers draw roughly 30-100 W; OCHRE's
gas-tankless reference hardcode uses 65 W on-cycle
(`vendors/OCHRE/ochre/Equipment/WaterHeater.py`). The fan is a vented
parasitic: it contributes real power and Rule R1 reactive power (pf 0.87
fan-motor class row) but adds no heat to the tank or zone.

**HPXML mapping**: the HPXML schema has no standard `WaterHeatingSystem`
element for water-heater fan power, so HARES reads
`WaterHeatingSystem/extension/FanPowerWatts`, the same extension convention
used for HVAC systems (and by OCHRE's HPXML parser). The optional `units`
attribute is checked at the hares-input boundary (`W` default per the element
name; `kW` converted; anything else rejected with a warning). Absent → 0 W,
leaving existing simulations unchanged.

### Port Interactions

- **Fuel**: `burner_input_w + active_pilot_power_w` (the pilot is zero while
  the high-limit cutout is tripped)
- **Electrical**: draft-fan power only, while the burner fires (real + Rule R1 reactive)
- **Thermal**: `tank.skin_loss_w() * skin_loss_fraction` (signed post-step
  jacket portion, positive out of the tank; the remainder leaves through the
  off-cycle central-flue draft, not into the zone)
- **Fluid**: DHW loop

## Heat Pump Water Heater (HPWH)

**Source**: `water_heater/heat_pump_wh.rs`, `water_heater/hpwh_compressor.rs`

### COP & Capacity Curves

Biquadratic functions of wet-bulb temperature and the condenser-weighted
lower-tank temperature:
```
COP(wb, T_tank) = c0 + c1*wb + c2*wb^2 + c3*T_tank + c4*T_tank^2 + c5*wb*T_tank
```

The curves are direct: `cop_scale` multiplies the active curve with no
midpoint re-normalization, so a unit rated `cop_rated` reports
`COP = cop_rated * cop_curve(wb, T_tank)`, the OCHRE, EnergyPlus and
OS-HPXML convention. The optional `cop_curve_is_normalized` field defaults
to `false` (direct scaling); an explicit `true` re-anchors the active curve
at the legacy reference conditions (`25 C` wet-bulb, `45 C` tank), including
the linear blend when the low-power curve is cross-faded in. Capacity curves
are never normalized.

`T_tank` is the condenser-weighted lower-tank temperature, not the whole-tank
average: the condenser heats the lower tank, so sensing the volume-weighted
average depresses post-draw COP on a stratified tank. The weighting is the
exact top-down interval-overlap projection of the 12-node OCHRE calibration
onto the tank's node count, computed once at initialization and shared by the
heat injection and the curve sensing. `tk::TANK_AVG_TEMP_C` telemetry remains
the volume-weighted whole-tank average.

The tank-temperature curve domain is `(0.0, 100.0) C`, so cold post-draw
lower-tank water is no longer clamped at `20 C` and the curve evaluates at its
true temperature. The inlet wet-bulb domain is also `(0.0, 100.0) C`, matching
OpenStudio-HPXML and EnergyPlus: dry winter air below `5 C` and hot low-power
operation above `45 C` evaluate at their true wet bulb instead of clamping.

### Condenser Heat Distribution

The condenser weights are one OCHRE-calibrated reference distribution,
`OCHRE_12NODE_CONDENSER_WEIGHTS = [0,0,0,0,0,5,10,15,20,25,30,5]` (top-down
index 0 is the hottest node, sum 110), projected onto the tank's node count by
exact top-down interval overlap and normalized once at initialization. The
6-node default projects to `[0,0,5,25,45,35] / 110`, 2 nodes to `[0.0, 1.0]`,
1 node to `[1.0]`, and 12 nodes to the literal calibration. The same
normalized slice drives both the heat injection and the curve sensing, with no
per-step allocation.

### Evaporator Cooling Effect

- Removes sensible heat from zone at SHR (default 0.88)
- Zone sensible gain = `-Q_evap * SHR` (cooling effect)
- Latent loss = `Q_evap * (1 - SHR)`

### Compressor Control

- Mutual exclusion (default) vs. simultaneous with backup element
- Ambient bounds: 7.2C-43.3C standard; 2.8C-62.8C low-power
- Minimum on-time: 600s default (prevents short-cycling)
- Backup element: fires at setpoint - offset (default 13C), 4500W default
- Backup is available only when the unit has one (`backup_element_power_w >
  0.0`): a backup-less 120 V unit never enters `BackupElement` mode. While the
  compressor is available, `hp_only_mode` suppresses the backup; whenever the
  compressor is locked out (ambient out of range or performance curves
  inoperable, including COP below `1.0`, nonpositive capacity, or non-finite
  curve outputs), an available backup element is the only heat source and runs
  even in `hp_only_mode`, matching OCHRE and OpenStudio-HPXML
- Under `MutuallyExclusive`, the compressor runs the normal band
  `(setpoint - offset, setpoint - deadband)`; at or below `setpoint - offset`
  the backup element takes over once the compressor's minimum on-time has
  elapsed, and then latches until the call for heat ends (the setpoint is
  reached), matching EnergyPlus/OCHRE, rather than chattering back to the
  compressor at the offset

### Coarse-Step Sub-Stepping

`HeatPumpWH::step` evaluates thermostat control, the compressor/backup
dispatch, the COP and capacity curves, and the tank on internal substeps of
at most `300 s` whenever the outer `dt` exceeds `300 s`. The partition is
exact in integer nanoseconds (`n = ceil(dt_ns / 300e9)`,
`base = dt_ns / n`, `rem = dt_ns % n`, `sub_ns = base + (k < rem)`), so the
substeps sum to the outer `dt` with no rounding drift: `900 s` becomes
`3 x 300 s` and `3600 s` becomes `12 x 300 s`. The substep count is driven
by the `dt: Duration` passed to `step`, never by the configured timestep,
and fails closed with `HaresError::Equipment` when it cannot be represented
as a `usize`. A `dt` of `300 s` or less is a single substep through the
shared `step_substep` evaluation and `commit_step` path; its result is
bitwise identical to the pre-change single-step result, so an edit to the
shared substep code can still move that path and must be checked against the
bitwise parity lane.

Before the loop the step resolves the once-per-step invariants: the
evaporator inlet (one wet-bulb solve per outer step), the fixture draw,
mains temperature, and appliance draw schedule reads (each cursor advances
exactly once), the draw and mixing-valve invariants, the grid/ZIP/voltage
multipliers, and the psychrometric fractions. Each substep then re-evaluates
control at the current condenser temperature, advances the min-on/off
timers by the substep duration, evaluates the curves (failing closed on a
non-finite COP), and steps the tank. Ports, telemetry, `CoreOutput`, the
draw tracker, the `ctrl_load_fraction` reset, and the demand-response
duration decrement commit once after the loop, so the schedule and control
commits stay once-per-step.

The outer step reports energy-weighted averages: every electric, reactive,
delivered-heat, zone/wall/latent-gain, unmet-load, and jacket-loss channel
accumulates `value * dt_sub` and divides once by the outer `dt`. On
partitioned steps, the published jacket-loss power is the duration-weighted
average of the pre-step `StratifiedTank::applied_skin_loss_w` (the pre-mixing
`total_skin_loss_w` the tank already computed) across substeps
(`sum(applied_skin_loss_w * dt_sub_s) / dt_s`), while single-substep
(`dt <= 300 s`) steps retain post-mixing `StratifiedTank::skin_loss_w()` for
bitwise parity. The reported `tk::COP` is
`sum_delivered_hp_j / sum_comp_elec_j` clamped to `[0, 8]` with the unclamped
zone heat extraction preserved. `tk::CAP_MULT`
is the mean of the substep multipliers weighted by seconds with positive
compressor electric power, or the duration-weighted average when every
substep has zero compressor electric power. `step` and `load_state` share one
`aggregate_operating_mode` helper, so `tk::OPERATING_MODE` and
`core_output.state.operating_mode` report and restore the same mode from the
final-substep compressor/backup flags widened by any aggregated component
draw. Earlier activity therefore remains visible
even when the final substep is off.

### Composite Control Temperature

Weighted average: `0.75 * T_upper_node + 0.25 * T_lower_node` (OCHRE convention for usable energy representation)

### HPXML Mapping and Autosizing

- `<HeatingCapacity>` is the compressor's thermal output `[W_th]` (HPXML
  v3.x/v4.x), mapped directly onto `compressor_power_w` and never multiplied
  by a COP. A non-finite or non-positive value fails closed. HPXML v5.0 and
  OpenStudio-HPXML v1.13 switch this element to electric input; a future
  schema gate must branch on the schema version.
- `<BackupHeatingCapacity>` is the backup element's electric capacity
  `[W_e]`, mapped onto `backup_element_power_w`. A non-finite or negative
  value fails closed; an explicit `0` is preserved for a backup-less 120 V
  unit, and an omitted element keeps the `4500 W` default.
- `<HPWHOperatingMode>` maps onto `hp_only_mode`: `hybrid/auto` selects
  `false`, `heat pump only` selects `true`, and an absent element leaves the
  hybrid default. An unsupported or unknown mode fails closed.

When `<HeatingCapacity>` is absent, the dwelling autosizer sizes the
compressor from the effective rated COP as `500 * cop_eff * autosize_factor`
(the OCHRE / OpenStudio-HPXML v1.12 compressor sizing), leaving
`backup_element_power_w` and the declared tank volume untouched. The
electric-resistance first-hour-rating sizing applies to the other water
heater classes only.

### Port Interactions

```mermaid
graph LR
    HPWH["HPWH"]
    HPWH -->|"compressor + fan + backup"| EL["Electrical Port"]
    HPWH -->|"evaporator cooling + jacket loss"| TH["Thermal Port<br/>(Zone)"]
    HPWH -->|"draw flow"| FL["Fluid Port<br/>(DHW Loop)"]
```

## Tankless / Instantaneous

**Source**: `water_heater/tankless.rs`

- On-demand heating with no storage. Ignition gates on the hot-side flow
  exceeding `min_flow_kg_s`; every non-firing step (Off, hot-side flow at or
  below the minimum, setpoint at or below inlet, zero duty, or zero capacity)
  adds no heat and passes water through at the inlet temperature.
- Tempered fixture delivery: the scheduled fixture draw is tempered to
  `fixture_delivery_temp_c` (default `40.6 C`, the same default as the four
  storage water heaters) through the shared thermostatic-mixing-valve
  `tmv_hot_fraction`, so only the hot-side fraction passes through the heat
  exchanger. For `T_mains < T_fix < T_set`, a within-capacity fixture draw
  therefore burns `(T_fix - T_mains) / (T_set - T_mains)` of the fuel an
  untempered draw burns. The wet appliances' hot-water draw is untempered and
  takes hot water directly.
- Capacity-limited: a draw whose instantaneous demand exceeds the rated (or
  power-limited) capacity fires at capacity and solves the coupled
  thermostatic-mixing-valve and heat-exchanger equilibrium in closed form.
  Thermal output stays capped while the outlet temperature falls below the
  setpoint. With an appliance draw, the outlet is continuous as the valve
  moves between diluted and full-hot operation and at the setpoint-capacity
  boundary. For a fixture-only draw with `T_mains < T_fix < T_set`, that
  boundary has no unique outlet, so the within-capacity branch retains setpoint
  priority.
- Non-electric tankless: fuel input =
  `thermal_output / efficiency`, plus a continuous ignition-controller
  standby parasitic on the electrical port. HPXML resolution supplies OCHRE's
  bedroom-indexed `5 + 60 * on_time_frac` W default (`ochre/utils/hpxml.py`),
  while direct typed construction without `parasitic_power_w` uses `0.0 W`.
  An explicit `parasitic_power_w` overrides either default, including `0.0`
  for the OpenStudio-HPXML zero stub. The divergence is recorded as D-042 in the
  [divergence ledger](../alignment/DIVERGENCES.md).
- Electric tankless: electrical input = `thermal_output / efficiency`, with
  no standby parasitic.
- UEF handling: a declared UEF is the energy factor directly (OCHRE's
  instantaneous-water-heater branch, `hpxml.py:1055-1058`, reads
  `energy_factor = uniform_energy_factor` with no conversion); the
  RESNET storage conversion (`EF = 0.9066·UEF + 0.0711`) applies to the
  storage tank's branch only (`gas.rs`). An explicit `energy_factor`
  wins over the UEF; the HPXML resolve's performance-adjustment
  defaults follow OCHRE's instantaneous defaults (0.94 UEF-sourced,
  0.92 EF-sourced).

## Grid Outage Behaviour

Water heaters gate on a **de-energized bus** (`!env.grid.bus_energized(bus_id)`),
never on the raw utility voltage: a home islanded on a battery/generator
keeps an energized bus and its water heating (see
[outage-behavior.md](../outage-behavior.md) for the system-wide semantics
that generalize this table to all equipment families). Gating happens
**at the root of dispatch** (control/element level), never by merely
zeroing the reported electric draw; tank energy change always equals
delivered heat minus losses:

| WH Type | During outage | Notes |
|---------|---------------|-------|
| Electric Resistance | Elements off: no tank heat, 0 W metered | Tank evolves exactly as if forced Off; hysteresis resumes on restoration |
| Heat Pump WH | Compressor, backup element, and standby parasitic off | Off-timer keeps advancing, so min-off-time is honoured at restoration |
| Electric Tankless | Cannot fire: outlet = inlet, 0 W metered | Resumes on restoration |
| Gas / Gas Tankless | Burner and pilot keep firing; electric parasitics (draft fan, ignition controller) drop to 0 W | Modelling simplification: a real power-vent unit would lock out without draft proving; HARES follows OCHRE in keeping gas water heating available when islanded |
| Indirect Tank | Unaffected | No electrical port; heat comes from the boiler loop |

## Demand Response Levels

All storage water heaters implement DR response:

| Level | Setpoint Offset | Load Fraction | Backup |
|-------|----------------|---------------|--------|
| Normal | 0C | 1.0 | Yes |
| Moderate | -3C | 1.0 | Yes |
| High | -6C | 0.8 | Yes |
| Critical | -10C | 0.5 | Yes |
| GridEmergency | 0C | 0.0 (full shed) | Locked out |

Duration auto-revert: timer decrements each step, reverts to Normal on expiration.

## Control Signals

| Signal | Effect |
|--------|--------|
| `ThermalSetpoint` | Override heating setpoint + deadband |
| `DutyCycle` | On fraction override |
| `ModeOverride` | Force Off/Heating/BackupElement |
| `LoadFraction` | Transient power multiplier (resets each step) |
| `UsageMultiplier { multiplier }` | Persistent runtime multiplier on the fixture and appliance DHW draw streams; finite and `>= 0.0`, orthogonal to `LoadFraction` heating duty, and persisted in each model's checkpoint |
| `PowerLimit` | Cap electrical/thermal input |
| `DemandResponse` | Level + optional duration (auto-revert) |

Safety cutout: if any node exceeds `max_tank_temp_c`, all heating is forced
off until the tank cools back to the limit. The cutout auto-resets; it does
not latch. Storage water heaters also treat any non-finite node as tripped,
using a per-node check so a NaN beside numeric nodes is not missed.
